//! `pocket resource cloudfront-waf update`: WAF の宣言だけを反映する。
//!
//! `pocket deploy` の WAF の手順との違い:
//! - secret は、対象の `allow_rules` の `header` が使うものだけを扱う (project の他の secret を
//!   作らない・消さない。container を deploy しないので、動いている Lambda が読む値を変えない)
//! - 宣言から外した secret は、WAF の更新が済んだ**後**に消す。更新に失敗して宣言を戻したときに、
//!   配布済みの値がそのまま使える
//! - stack が無ければ作らずに止まる (WebACL を CloudFront に付けるのは deploy)

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{bail, Context as _, Result};
use magic_pocket_settings::context::{CloudFrontContext, Context, SecretsContext};
use magic_pocket_settings::model::StoreType;

use super::edge::Kind;
use super::{load, EdgeTarget};
use crate::cli_env::CliEnv;
use crate::deploy::edge::{
    echo_allow_rules, echo_rate_limits, waf_header_keys, waf_stack_from_store, EdgeDeploy,
    EdgeWaits, EDGE_REGION,
};
use crate::deploy::mediator::Mediator;
use crate::deploy::secret_store::{AwsSecretStore, ManagedSecrets, SecretStore};
use crate::deploy::stacks::{AwsStacks, Stacks};
use crate::stack::cloudfront as cf_stack;
use crate::stack::ops::ResourceStatus;
use crate::status::report::Evaluator;
use crate::status::resource::Resource;
use crate::status::sink::Sink;

/// 差分の前後に出す行数
const DIFF_CONTEXT: usize = 3;

pub async fn waf_update(
    cli: &CliEnv,
    target: &EdgeTarget,
    dry_run: bool,
    sink: &mut dyn Sink,
) -> Result<()> {
    let stage = &target.stage.stage;
    // 省略すると全部が対象になる。変数の渡し忘れで、意図しない WAF まで更新しない
    if target.name.as_deref() == Some("") {
        bail!("--name が空です (全部を対象にするときは --name を付けないでください)");
    }
    let (context, sdk) = load(cli, stage).await?;
    let targets = Kind::Waf.targets(&context, target.name.as_deref())?;
    if targets.is_empty() {
        bail!("[cloudfront.<name>.waf] の宣言がある cloudfront がありません");
    }

    // 1 件でも更新できない stack があれば、どの対象にも書かない
    let mut evaluator = super::evaluator(&context, &sdk);
    let mut selected = Vec::new();
    let mut blocked = Vec::new();
    for cf in targets {
        let status = evaluator.status(&Resource::CloudFrontWaf(cf), sink).await?;
        match blocked_reason(status, stage) {
            Some(reason) => blocked.push(format!(
                "  - {} ({}): {reason}",
                cf.name,
                cf_stack::waf_stack_name(cf)
            )),
            None => selected.push((cf, status)),
        }
    }
    if !blocked.is_empty() {
        bail!(
            "更新できない WAF の stack があるため、何も変更していません:\n{}",
            blocked.join("\n")
        );
    }

    let (stacks, store) = (AwsStacks { sdk: &sdk }, AwsSecretStore::new(sdk.clone()));
    let shared = shared_view(&context);
    let stored = match &shared {
        Some(view) => evaluator.managed_secrets(view).await?.unwrap_or_default(),
        None => ManagedSecrets::new(),
    };
    // 対象でない WAF が使っている secret を消さないように、全部の cloudfront の分を読む
    // (waf 宣言を消した後も、deploy するまでは WebACL が付いたまま)
    let mut bodies = BTreeMap::new();
    for (_, cf) in context.cloudfront.iter() {
        let name = cf_stack::waf_stack_name(cf);
        if let Some(body) = stacks.template(EDGE_REGION, &name).await? {
            bodies.insert(name, body);
        }
    }
    let plans = plan(&context, selected, &stored, bodies)?;
    for plan in &plans {
        show(plan, sink);
    }
    if dry_run {
        sink.info("--dry-run のため反映しません");
        return Ok(());
    }

    let edge = EdgeDeploy {
        stacks: &stacks,
        store: &store,
        waits: EdgeWaits::default(),
    };
    let mediator = Mediator {
        ctx: &context,
        store: &store,
    };
    for plan in plans
        .iter()
        .filter(|p| p.status != ResourceStatus::Completed)
    {
        let name = &plan.cf.name;
        let stored = mediator
            .ensure_waf_allow_secrets(waf_header_keys(plan.cf))
            .await?;
        let stack = waf_stack_from_store(plan.cf, &stored)?;
        edge.waf_apply(&stack).await.with_context(|| {
            format!(
                "cloudfront '{name}' の WAF を更新できませんでした (宣言から外した secret は\
                 消していません。原因を直して、同じコマンドを再実行してください)"
            )
        })?;
        sink.success(&format!("cloudfront '{name}' の WAF を更新しました"));
        if let Some(view) = shared.as_ref().filter(|_| !plan.delete.is_empty()) {
            let keys = join(&plan.delete);
            store
                .delete_keys(view, &plan.delete)
                .await
                .with_context(|| {
                    format!(
                        "WAF は更新しましたが、使わなくなった secret を消せませんでした ({}): {keys}\n\
                         どの WAF でも使われていない値です。次に container を更新する `pocket deploy` が消します",
                        view.pocket_key
                    )
                })?;
            sink.info(&format!(
                "使わなくなった secret を消しました ({}): {keys}",
                view.pocket_key
            ));
        }
    }
    Ok(())
}

/// 共有 store の view。
///
/// 最後の `header` を外して secret の宣言が 1 つも無くなった project では、Context に view が無い。
/// `[container.<name>.secrets]` が無ければ store と名前は既定なので、それで組む (残った値を消すため)
fn shared_view(context: &Context) -> Option<SecretsContext> {
    if context.secrets.is_some() {
        return context.secrets.clone();
    }
    let general = context.general.as_ref()?;
    let (stage, project) = (&context.stage, &context.project_name);
    Some(SecretsContext {
        store: StoreType::default(),
        managed: Default::default(),
        user: Default::default(),
        extra_resources: Vec::new(),
        require_list_secrets: false,
        region: general.region.clone(),
        pocket_key: format!("{stage}-{project}-{}", general.namespace),
        stage: stage.clone(),
        project_name: project.clone(),
        allowed_sm_resources: Vec::new(),
        allowed_ssm_resources: Vec::new(),
    })
}

/// 更新できない状態なら、その理由と次の手
fn blocked_reason(status: ResourceStatus, stage: &str) -> Option<String> {
    match status {
        ResourceStatus::NoExist => Some(format!(
            "stack がありません。先に `pocket deploy --stage {stage}` で作ってください"
        )),
        ResourceStatus::Failed => {
            Some("stack が失敗した状態です。AWS コンソールで確認してください".to_string())
        }
        ResourceStatus::Progress => {
            Some("stack が更新中です。完了を待ってから再実行してください".to_string())
        }
        ResourceStatus::Completed | ResourceStatus::RequireUpdate => None,
    }
}

/// 対象 1 件に行うこと
struct Plan<'c> {
    cf: &'c CloudFrontContext,
    status: ResourceStatus,
    /// template の行の差分 (secret の値は key の名前に替えてある)
    diff: Vec<String>,
    /// 作る header secret の key
    create: BTreeSet<String>,
    /// 更新の後に消す header secret の key
    delete: BTreeSet<String>,
}

/// 対象を順に反映したときの差分と、作る・消す secret を決める (AWS は呼ばない)。
///
/// `bodies` は、全 cloudfront の deploy 済みの WAF の template (stack 名 → 本文)
fn plan<'c>(
    context: &Context,
    targets: Vec<(&'c CloudFrontContext, ResourceStatus)>,
    stored: &ManagedSecrets,
    mut bodies: BTreeMap<String, String>,
) -> Result<Vec<Plan<'c>>> {
    let mut values: BTreeMap<String, String> = stored
        .iter()
        .filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_string())))
        .collect();
    let mut plans = Vec::new();
    for (cf, status) in targets {
        let mut create = BTreeSet::new();
        for key in waf_header_keys(cf) {
            if !values.contains_key(key) {
                // まだ無い値の代わり (store のどの値とも一致しない)
                values.insert(key.clone(), format!("(new {key})"));
                create.insert(key.clone());
            }
        }
        let stack = cf_stack::waf_stack(cf, &values)?;
        let old = bodies
            .insert(stack.name.clone(), stack.body.clone())
            .unwrap_or_default();
        plans.push(Plan {
            cf,
            status,
            diff: diff_lines(
                &comparable_lines(&old, &values),
                &comparable_lines(&stack.body, &values),
            ),
            create,
            delete: unused_keys(context, &values, &old, &bodies),
        });
    }
    Ok(plans)
}

/// 対象の更新で使われなくなり、消してよい secret の key。
///
/// WAF の header secret だったことは、値が更新前の template (`old`) に入っていたことで見分ける
/// (宣言から外れた key には、種類の情報が残っていない)
fn unused_keys(
    context: &Context,
    values: &BTreeMap<String, String>,
    old: &str,
    bodies: &BTreeMap<String, String>,
) -> BTreeSet<String> {
    let views = context.secrets.iter().chain(
        context
            .container
            .iter()
            .filter_map(|(_, c)| c.secrets.as_ref()),
    );
    let declared: BTreeSet<&String> = views.flat_map(|view| view.managed.keys()).collect();
    let removed = header_values(old);
    let used: BTreeSet<&str> = bodies
        .values()
        .flat_map(|body| header_values(body))
        .collect();
    values
        .iter()
        .filter(|(key, value)| {
            !declared.contains(key)
                && removed.contains(value.as_str())
                && !used.contains(value.as_str())
        })
        .map(|(key, _)| key.clone())
        .collect()
}

/// template の行と、その行が allow rule の header secret の照合なら、その値
fn lines_with_secret(body: &str) -> impl Iterator<Item = (&str, Option<&str>)> {
    let mut in_header = false;
    body.lines().map(move |line| {
        let text = line.trim();
        if text == "Name: x-pocket-waf-allow" {
            in_header = true;
        } else if let Some(value) = text.strip_prefix("SearchString:").filter(|_| in_header) {
            in_header = false;
            return (line, Some(value.trim().trim_matches('"')));
        }
        (line, None)
    })
}

/// template に入っている header secret の値
fn header_values(body: &str) -> BTreeSet<&str> {
    lines_with_secret(body)
        .filter_map(|(_, value)| value)
        .collect()
}

/// 差分の比較と表示に使う行。
///
/// - secret の値は key の名前に替える (端末や CI のログに残さない)
/// - コメントの行を除き、ASCII 以外の文字を `?` に替える。CloudFormation の GetTemplate は
///   ASCII 以外の文字を `?` に替えて返すので、そのまま比べるとコメントの全部が差分になる
fn comparable_lines(body: &str, values: &BTreeMap<String, String>) -> Vec<String> {
    lines_with_secret(body)
        .filter(|(line, _)| !line.trim_start().starts_with('#'))
        .map(|(line, secret)| {
            let Some(secret) = secret else {
                return line
                    .chars()
                    .map(|c| if c.is_ascii() { c } else { '?' })
                    .collect();
            };
            let indent = &line[..line.len() - line.trim_start().len()];
            let label = match values.iter().find(|(_, value)| *value == secret) {
                Some((key, _)) => format!("(managed secret {key})"),
                None => "(store に無い値)".to_string(),
            };
            format!("{indent}SearchString: \"{label}\"")
        })
        .collect()
}

/// 行の差分 (`- ` / `+ `) と、その前後 [`DIFF_CONTEXT`] 行。離れた箇所の間は `...`
fn diff_lines(old: &[String], new: &[String]) -> Vec<String> {
    // lcs[i][j]: old[i..] と new[j..] の最長の共通部分列の長さ
    let mut lcs = vec![vec![0usize; new.len() + 1]; old.len() + 1];
    for i in (0..old.len()).rev() {
        for j in (0..new.len()).rev() {
            lcs[i][j] = if old[i] == new[j] {
                lcs[i + 1][j + 1] + 1
            } else {
                lcs[i + 1][j].max(lcs[i][j + 1])
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    let mut lines: Vec<(char, &str)> = Vec::new();
    while i < old.len() || j < new.len() {
        if i < old.len() && j < new.len() && old[i] == new[j] {
            lines.push((' ', &old[i]));
            i += 1;
            j += 1;
        } else if i < old.len() && (j == new.len() || lcs[i + 1][j] >= lcs[i][j + 1]) {
            lines.push(('-', &old[i]));
            i += 1;
        } else {
            lines.push(('+', &new[j]));
            j += 1;
        }
    }
    let mut result = Vec::new();
    let mut last = None;
    for (at, (mark, line)) in lines.iter().enumerate() {
        let near = at.saturating_sub(DIFF_CONTEXT)..lines.len().min(at + DIFF_CONTEXT + 1);
        if lines[near].iter().all(|(mark, _)| *mark == ' ') {
            continue;
        }
        if last.is_some_and(|last| last + 1 < at) {
            result.push("...".to_string());
        }
        last = Some(at);
        result.push(format!("{mark} {line}"));
    }
    result
}

fn join(keys: &BTreeSet<String>) -> String {
    keys.iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ")
}

fn show(plan: &Plan<'_>, sink: &mut dyn Sink) {
    sink.info(&format!("[{}]", plan.cf.name));
    echo_rate_limits(plan.cf, sink);
    echo_allow_rules(plan.cf, sink);
    if plan.status == ResourceStatus::Completed {
        sink.success("差分はありません");
        return;
    }
    if plan.diff.is_empty() {
        sink.info(
            "WAF の stack を更新しますが、表示できる差分はありません \
             (template のコメントか、ASCII 以外の文字だけが違います)",
        );
    }
    for line in &plan.diff {
        sink.print(line);
    }
    if !plan.create.is_empty() {
        sink.info(&format!("作る secret: {}", join(&plan.create)));
    }
    if !plan.delete.is_empty() {
        sink.info(&format!("更新の後に消す secret: {}", join(&plan.delete)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_string).collect()
    }

    #[test]
    fn test_diff_lines_shows_changes_with_context() {
        let old = lines("a b c d e f g h i j k l m n");
        assert_eq!(diff_lines(&old, &old), Vec::<String>::new());
        // 離れた 2 箇所 (置き換えと追加) は、間を ... で分ける
        let new = lines("a X c d e f g h i j k l m n Y");
        assert_eq!(
            diff_lines(&old, &new),
            ["  a", "- b", "+ X", "  c", "  d", "  e", "...", "  l", "  m", "  n", "+ Y"]
        );
        assert_eq!(diff_lines(&[], &lines("a")), ["+ a"]);
        assert_eq!(diff_lines(&lines("a"), &[]), ["- a"]);
    }

    #[test]
    fn test_comparable_lines_hide_secrets_and_ignore_mangled_comments() {
        let body = |path: &str, value: &str| {
            format!(
                "# 日本語のコメント\nRules:\n  SearchString: \"{path}\"\n  Name: x-pocket-waf-allow\n  \
                 PositionalConstraint: EXACTLY\n  SearchString: \"{value}\"\n"
            )
        };
        let values = BTreeMap::from([("G1".to_string(), "v1".to_string())]);
        let shown = comparable_lines(&body("/あ", "v1"), &values);
        assert_eq!(
            shown,
            [
                "Rules:",
                "  SearchString: \"/?\"",
                "  Name: x-pocket-waf-allow",
                "  PositionalConstraint: EXACTLY",
                "  SearchString: \"(managed secret G1)\"",
            ]
        );
        // GetTemplate が返す形 (ASCII 以外が `?`) とも一致する
        let mangled = body("/?", "v1").replace("日本語のコメント", "????????");
        assert_eq!(comparable_lines(&mangled, &values), shown);
        // store に無い値も、そのまま出さない
        let unknown = comparable_lines(&body("/a", "leaked"), &values).join("\n");
        assert!(unknown.contains("(store に無い値)"), "{unknown}");
        assert!(!unknown.contains("leaked"), "{unknown}");
        assert_eq!(header_values(&body("/a", "v1")), BTreeSet::from(["v1"]));
    }
}
