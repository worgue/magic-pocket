//! 宣言 (`pocket.toml`) に無いのに AWS に残っている pocket 管理リソースの検出。
//!
//! deploy / destroy / status は宣言だけを見るので、宣言を先に外したリソースは誰も見なくなり、
//! 課金が続く。status と deploy の最後に、名前から導けるものだけを探して警告する
//! (消すのは、宣言を戻してからの既存のコマンド。ここでは消さない)。
//!
//! 見るもの: container の stack・RDS cluster・backup plan。VPC (名前を宣言なしでは導けない)・
//! DSQL cluster・CloudFront / inbound の stack・0.29.0 より前の container stack は見ない。
//!
//! AWS から取った結果は [`Lookups`] にまとめ、判定と文言は純関数 ([`report`]) にしてある

use anyhow::Result;
use magic_pocket_settings::context::Context;

use crate::aws_util::error_code;
use crate::deploy::migrations::resource_prefix;

/// container の template (`templates/cloudformation/container.yaml`) の Description。
///
/// container の stack に所有を示すタグは無いので、名前の形に加えてこれで種類を確かめる
/// (`…-container-vpc` という名前の VPC の stack などを取り違えない)
pub const CONTAINER_TEMPLATE_DESCRIPTION: &str = "lambda configuration for webapp";

/// 権限不足の error code (CloudFormation・RDS は `AccessDenied`、Backup は `…Exception`)
const ACCESS_DENIED_CODES: [&str; 2] = ["AccessDenied", "AccessDeniedException"];

/// 探す対象 (宣言から導く)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Targets {
    pub region: String,
    /// `{stage}-{project}-container-`
    pub container_stack_prefix: String,
    pub declared_containers: Vec<String>,
    /// managed な `[rds]` の宣言が無いときの、在りうる cluster の識別子
    pub rds_cluster: Option<String>,
    /// 宣言済みの DB に対応しない backup plan の名前
    pub backup_plans: Vec<String>,
}

/// 宣言から、残っていないかを調べる対象を決める (`[general]` が無ければ `None`)
pub fn targets(ctx: &Context) -> Result<Option<Targets>> {
    let Some(general) = ctx.general.as_ref() else {
        return Ok(None);
    };
    let prefix = resource_prefix(ctx)?;
    let rds_declared = ctx.rds.as_ref().is_some_and(|rds| rds.managed);
    let declared_plans: &[String] = ctx
        .backup
        .as_ref()
        .map(|backup| backup.cleanup_plan_names.as_slice())
        .unwrap_or_default();
    let backup_plans = ["backup-rds", "backup-dsql", "dsql-backup"]
        .iter()
        .map(|suffix| format!("{prefix}{suffix}"))
        .filter(|name| !declared_plans.contains(name))
        .collect();
    Ok(Some(Targets {
        region: general.region.clone(),
        container_stack_prefix: format!("{}-{}-container-", ctx.stage, ctx.project_name),
        declared_containers: ctx.container.keys().cloned().collect(),
        rds_cluster: (!rds_declared).then(|| format!("{prefix}aurora")),
        backup_plans,
    }))
}

/// 宣言に無いのに残っているもの
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Orphan {
    Container { name: String, stack: String },
    RdsCluster { id: String },
    BackupPlan { name: String },
}

/// AWS から取った結果 (種類ごと。調べなかった種類は `None`)
pub struct Lookups {
    /// region の stack の (名前, template の Description)
    pub stacks: Result<Vec<(String, Option<String>)>>,
    pub rds_cluster_exists: Option<Result<bool>>,
    pub backup_plan_names: Option<Result<Vec<String>>>,
}

/// container 名の形 (`pocket.settings` の `_CONTAINER_NAME_RE` = `^[a-z][a-z0-9]{0,31}$`)
fn is_container_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && name.len() <= 32
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
}

/// stack の一覧から、宣言に無い container の stack を選ぶ (名前順)。
///
/// 名前が `{stage}-{project}-container-{container 名}` の形で、template の Description が
/// container のものである stack だけを選ぶ
pub fn orphan_containers(targets: &Targets, stacks: &[(String, Option<String>)]) -> Vec<Orphan> {
    let mut found: Vec<(String, String)> = stacks
        .iter()
        .filter(|(_, description)| description.as_deref() == Some(CONTAINER_TEMPLATE_DESCRIPTION))
        .filter_map(|(stack, _)| {
            let name = stack.strip_prefix(&targets.container_stack_prefix)?;
            (is_container_name(name) && !targets.declared_containers.iter().any(|d| d == name))
                .then(|| (name.to_string(), stack.clone()))
        })
        .collect();
    found.sort();
    found.dedup();
    found
        .into_iter()
        .map(|(name, stack)| Orphan::Container { name, stack })
        .collect()
}

/// 見つかった 1 件の警告 (種類と名前の行、消し方の行)
fn orphan_lines(stage: &str, orphan: &Orphan) -> [String; 2] {
    match orphan {
        Orphan::Container { name, stack } => [
            format!("宣言 (pocket.toml) に無い container の stack が残っています: {stack}"),
            format!(
                "  消すには: [container.{name}] を宣言に戻して \
                 `pocket resource container destroy --stage={stage} --container={name}` を実行します \
                 (stack 名と template の種類からの推定です。消す前に stack 名を確かめてください)"
            ),
        ],
        Orphan::RdsCluster { id } => [
            format!("宣言 (pocket.toml) に無い RDS cluster が残っています: {id}"),
            format!(
                "  消すには: 元と同じ [rds] (と [vpc]) を宣言に戻して \
                 `pocket resource rds destroy --stage={stage}` を実行します"
            ),
        ],
        Orphan::BackupPlan { name } if name.ends_with("backup-rds") => [
            format!("宣言 (pocket.toml) に無い backup plan が残っています: {name}"),
            format!(
                "  消すには: 元と同じ [rds] (と [vpc]) を宣言に戻して \
                 `pocket resource rds destroy --stage={stage}` を実行します \
                 (cluster が既に無くても plan を削除します)"
            ),
        ],
        Orphan::BackupPlan { name } => [
            format!("宣言 (pocket.toml) に無い backup plan が残っています: {name}"),
            "  消すには: AWS Backup で selection → plan の順に削除します \
             (pocket のコマンドでは消せません)"
                .to_string(),
        ],
    }
}

/// 取得結果から警告の行を作る (何も残っておらず、error も無ければ空)。
///
/// 取得の error は、権限不足に限らず警告にして他の種類を続ける
/// (検査のせいで status / deploy を失敗にしない)
pub fn report(stage: &str, targets: &Targets, lookups: Lookups) -> Vec<String> {
    let mut orphans = Vec::new();
    // (種類, 要る Action, error)
    let mut failed: Vec<(&str, &str, anyhow::Error)> = Vec::new();
    match lookups.stacks {
        Ok(stacks) => orphans.extend(orphan_containers(targets, &stacks)),
        Err(e) => failed.push(("container の stack", "cloudformation:ListStacks", e)),
    }
    match (targets.rds_cluster.as_ref(), lookups.rds_cluster_exists) {
        (Some(id), Some(Ok(true))) => orphans.push(Orphan::RdsCluster { id: id.clone() }),
        (_, Some(Err(e))) => failed.push(("RDS cluster", "rds:DescribeDBClusters", e)),
        _ => {}
    }
    match lookups.backup_plan_names {
        Some(Ok(names)) => {
            for plan in targets.backup_plans.iter().filter(|p| names.contains(p)) {
                orphans.push(Orphan::BackupPlan { name: plan.clone() });
            }
        }
        Some(Err(e)) => failed.push(("backup plan", "backup:ListBackupPlans", e)),
        None => {}
    }

    let mut lines: Vec<String> = orphans
        .iter()
        .flat_map(|orphan| orphan_lines(stage, orphan))
        .collect();
    let (denied, other): (Vec<_>, Vec<_>) = failed
        .into_iter()
        .partition(|(_, _, e)| error_code(e).is_some_and(|c| ACCESS_DENIED_CODES.contains(&c)));
    if !denied.is_empty() {
        let kinds: Vec<&str> = denied.iter().map(|(kind, _, _)| *kind).collect();
        let actions: Vec<&str> = denied.iter().map(|(_, action, _)| *action).collect();
        lines.push(format!(
            "宣言に無い {} が残っているかを確認できませんでした (権限不足)。\
             {} の権限を足して再実行すると確認できます",
            kinds.join("・"),
            actions.join(" / ")
        ));
    }
    for (kind, _, error) in other {
        lines.push(format!(
            "宣言に無い {kind} が残っているかを確認できませんでした: {error:#}"
        ));
    }
    lines
}

#[cfg(test)]
mod tests {
    use anyhow::anyhow;

    use super::*;
    use crate::aws_util::AwsError;
    use crate::stack::testing::{repo_root, vector_context};

    fn sample() -> Targets {
        Targets {
            region: "ap-northeast-1".to_string(),
            container_stack_prefix: "dev-myprj-container-".to_string(),
            declared_containers: vec!["main".to_string()],
            rds_cluster: Some("dev-myprj-aurora".to_string()),
            backup_plans: vec![
                "dev-myprj-backup-rds".to_string(),
                "dev-myprj-backup-dsql".to_string(),
                "dev-myprj-dsql-backup".to_string(),
            ],
        }
    }

    fn stack(name: &str, description: Option<&str>) -> (String, Option<String>) {
        (name.to_string(), description.map(str::to_string))
    }

    fn container_stack(name: &str) -> (String, Option<String>) {
        stack(name, Some(CONTAINER_TEMPLATE_DESCRIPTION))
    }

    fn aws_error(operation: &str, code: &str) -> anyhow::Error {
        anyhow::Error::new(AwsError {
            operation: operation.to_string(),
            code: code.to_string(),
            message: "not authorized".to_string(),
        })
    }

    fn nothing() -> Lookups {
        Lookups {
            stacks: Ok(Vec::new()),
            rds_cluster_exists: Some(Ok(false)),
            backup_plan_names: Some(Ok(Vec::new())),
        }
    }

    #[test]
    fn test_description_matches_container_template() {
        let template = std::fs::read_to_string(
            repo_root().join("crates/pocket-cli/templates/cloudformation/container.yaml"),
        )
        .unwrap();
        let line = format!("Description: {CONTAINER_TEMPLATE_DESCRIPTION}");
        assert!(template.lines().any(|l| l == line), "{line}");
    }

    #[test]
    fn test_orphan_containers_picks_undeclared_container_stacks() {
        let stacks = [
            container_stack("dev-myprj-container-web"),
            container_stack("dev-myprj-container-api2"),
            // 宣言済み
            container_stack("dev-myprj-container-main"),
        ];
        assert_eq!(
            orphan_containers(&sample(), &stacks),
            [
                Orphan::Container {
                    name: "api2".to_string(),
                    stack: "dev-myprj-container-api2".to_string()
                },
                Orphan::Container {
                    name: "web".to_string(),
                    stack: "dev-myprj-container-web".to_string()
                },
            ]
        );
    }

    #[test]
    fn test_orphan_containers_ignores_lookalikes() {
        let long = format!("dev-myprj-container-{}", "a".repeat(33));
        let stacks = [
            // 旧形式 (0.29.0 より前)
            container_stack("dev-myprj-container"),
            container_stack("dev-myprj-container-"),
            // 別の project・別の stage
            container_stack("dev-myprj-container-foo-container-web"),
            container_stack("dev-myprj-containers-x"),
            container_stack("dev-myprj2-container-web"),
            container_stack("stg-dev-myprj-container-web"),
            // container 名の形でない
            container_stack("dev-myprj-container-Web"),
            container_stack("dev-myprj-container-my-web"),
            container_stack("dev-myprj-container-1web"),
            container_stack(&long),
            // container の template でない (`dev-myprj-container` という名前の VPC の stack など)
            stack(
                "dev-myprj-container-vpc",
                Some("vpc stack created by zerode"),
            ),
            stack("dev-myprj-container-other", None),
        ];
        assert_eq!(orphan_containers(&sample(), &stacks), []);
    }

    #[test]
    fn test_targets_skip_declared_rds() {
        let targets = targets(&vector_context("toml/rds.dev")).unwrap().unwrap();
        assert_eq!(targets.rds_cluster, None);
        assert!(!targets.backup_plans.is_empty());
        assert!(
            targets
                .backup_plans
                .iter()
                .all(|p| !p.ends_with("backup-rds")),
            "{:?}",
            targets.backup_plans
        );
        assert!(targets.backup_plans.iter().all(|p| p.contains("dsql")));
    }

    #[test]
    fn test_targets_without_database_and_container() {
        let mut ctx = vector_context("toml/default.dev");
        assert!(ctx.rds.is_none() && ctx.dsql.is_none());
        let prefix = resource_prefix(&ctx).unwrap();
        let with_container = targets(&ctx).unwrap().unwrap();
        assert_eq!(
            with_container.container_stack_prefix,
            format!("dev-{}-container-", ctx.project_name)
        );
        assert_eq!(
            with_container.declared_containers,
            ctx.container.keys().cloned().collect::<Vec<_>>()
        );
        assert_eq!(with_container.rds_cluster, Some(format!("{prefix}aurora")));
        assert_eq!(
            with_container.backup_plans,
            [
                format!("{prefix}backup-rds"),
                format!("{prefix}backup-dsql"),
                format!("{prefix}dsql-backup"),
            ]
        );
        // container を全部外した宣言でも、同じ対象を調べる
        ctx.container.0.clear();
        let without = targets(&ctx).unwrap().unwrap();
        assert!(without.declared_containers.is_empty());
        assert_eq!(without.rds_cluster, with_container.rds_cluster);
        assert_eq!(without.backup_plans, with_container.backup_plans);
    }

    #[test]
    fn test_targets_skip_declared_dsql_plans() {
        let ctx = vector_context("example/example-dsql.sandbox");
        let prefix = resource_prefix(&ctx).unwrap();
        let targets = targets(&ctx).unwrap().unwrap();
        assert_eq!(targets.backup_plans, [format!("{prefix}backup-rds")]);
        assert_eq!(targets.rds_cluster, Some(format!("{prefix}aurora")));
    }

    #[test]
    fn test_report_is_empty_when_nothing_remains() {
        assert_eq!(report("dev", &sample(), nothing()), Vec::<String>::new());
        // 調べなかった種類があっても同じ
        let lookups = Lookups {
            stacks: Ok(vec![container_stack("dev-myprj-container-main")]),
            rds_cluster_exists: None,
            backup_plan_names: None,
        };
        assert_eq!(report("dev", &sample(), lookups), Vec::<String>::new());
    }

    #[test]
    fn test_report_lists_name_and_how_to_remove() {
        let lookups = Lookups {
            stacks: Ok(vec![container_stack("dev-myprj-container-web")]),
            rds_cluster_exists: Some(Ok(true)),
            backup_plan_names: Some(Ok(vec![
                "other-plan".to_string(),
                "dev-myprj-backup-dsql".to_string(),
                "dev-myprj-backup-rds".to_string(),
            ])),
        };
        assert_eq!(
            report("dev", &sample(), lookups),
            [
                "宣言 (pocket.toml) に無い container の stack が残っています: dev-myprj-container-web",
                "  消すには: [container.web] を宣言に戻して \
                 `pocket resource container destroy --stage=dev --container=web` を実行します \
                 (stack 名と template の種類からの推定です。消す前に stack 名を確かめてください)",
                "宣言 (pocket.toml) に無い RDS cluster が残っています: dev-myprj-aurora",
                "  消すには: 元と同じ [rds] (と [vpc]) を宣言に戻して \
                 `pocket resource rds destroy --stage=dev` を実行します",
                "宣言 (pocket.toml) に無い backup plan が残っています: dev-myprj-backup-rds",
                "  消すには: 元と同じ [rds] (と [vpc]) を宣言に戻して \
                 `pocket resource rds destroy --stage=dev` を実行します \
                 (cluster が既に無くても plan を削除します)",
                "宣言 (pocket.toml) に無い backup plan が残っています: dev-myprj-backup-dsql",
                "  消すには: AWS Backup で selection → plan の順に削除します \
                 (pocket のコマンドでは消せません)",
            ]
        );
    }

    #[test]
    fn test_report_ignores_plans_of_declared_databases() {
        let mut targets = sample();
        targets.rds_cluster = None;
        targets.backup_plans = vec!["dev-myprj-backup-dsql".to_string()];
        let lookups = Lookups {
            stacks: Ok(Vec::new()),
            rds_cluster_exists: None,
            backup_plan_names: Some(Ok(vec!["dev-myprj-backup-rds".to_string()])),
        };
        assert_eq!(report("dev", &targets, lookups), Vec::<String>::new());
    }

    #[test]
    fn test_report_continues_when_one_lookup_is_denied() {
        let lookups = Lookups {
            stacks: Ok(vec![container_stack("dev-myprj-container-web")]),
            rds_cluster_exists: Some(Err(aws_error("rds describe_db_clusters", "AccessDenied"))),
            backup_plan_names: Some(Ok(vec!["dev-myprj-dsql-backup".to_string()])),
        };
        let lines = report("dev", &sample(), lookups);
        assert_eq!(lines.len(), 5, "{lines:?}");
        assert!(lines[0].ends_with("dev-myprj-container-web"));
        assert!(lines[2].ends_with("dev-myprj-dsql-backup"));
        assert_eq!(
            lines[4],
            "宣言に無い RDS cluster が残っているかを確認できませんでした (権限不足)。\
             rds:DescribeDBClusters の権限を足して再実行すると確認できます"
        );
    }

    #[test]
    fn test_report_joins_denied_lookups_into_one_line() {
        let lookups = Lookups {
            stacks: Err(aws_error("cloudformation list_stacks", "AccessDenied")),
            rds_cluster_exists: Some(Err(aws_error("rds describe_db_clusters", "AccessDenied"))),
            backup_plan_names: Some(Err(aws_error(
                "backup list_backup_plans",
                "AccessDeniedException",
            ))),
        };
        assert_eq!(
            report("dev", &sample(), lookups),
            [
                "宣言に無い container の stack・RDS cluster・backup plan が残っているかを\
                 確認できませんでした (権限不足)。\
                 cloudformation:ListStacks / rds:DescribeDBClusters / backup:ListBackupPlans \
                 の権限を足して再実行すると確認できます"
            ]
        );
    }

    #[test]
    fn test_report_shows_other_errors_with_text() {
        let lookups = Lookups {
            stacks: Err(aws_error("cloudformation list_stacks", "Throttling")),
            rds_cluster_exists: Some(Ok(false)),
            backup_plan_names: Some(Err(anyhow!("backup list_backup_plans: timeout"))),
        };
        assert_eq!(
            report("dev", &sample(), lookups),
            [
                "宣言に無い container の stack が残っているかを確認できませんでした: \
                 cloudformation list_stacks: Throttling: not authorized",
                "宣言に無い backup plan が残っているかを確認できませんでした: \
                 backup list_backup_plans: timeout",
            ]
        );
    }
}
