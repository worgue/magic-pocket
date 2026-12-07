//! `pocket destroy` の本体。手順の順と文言は [`super::destroy`]、ここは各手順を
//! AWS の部品につなぐ

use anyhow::{Context as _, Result};
use magic_pocket_settings::context::{ContainerContext, Context, VpcContext};

use super::backup::{AwsBackup, BackupApi as _, BackupDeploy};
use super::destroy::{
    self, ContainerFact, DestroyOps, DestroyOptions, Facts, OwnSecretStore, RecoveryPoints, Step,
    VpcFact,
};
use super::edge::{EdgeDeploy, EdgeWaits, EDGE_REGION};
use super::efs::{self, AwsEfs};
use super::inbound::AwsInbound;
use super::inbound_domain::AwsInboundDomain;
use super::interaction::{Interaction, Prompt as _};
use super::migrations::{self, Repositories as _};
use super::parts;
use super::run::AwsRepositories;
use super::secret_store::AwsSecretStore;
use super::stacks::{AwsStacks, Stacks as _};
use super::state::StateStore;
use super::stored_value::AwsStoredValues;
use super::vpc::AwsVpcNetwork;
use super::{dsql, s3};
use crate::aws_util::{has_code, sdk_error, Sdk};
use crate::cli_env::CliEnv;
use crate::context::load_context;
use crate::image_build::codebuild::Names;
use crate::stack::cloudfront as cf_stack;
use crate::stack::ops::{cfn_status, ResourceStatus, StackDescription, WaitOptions};
use crate::stack::vpc as vpc_stack;
use crate::status::aws::AwsEvaluator;
use crate::status::report::Evaluator as _;
use crate::status::resource::Resource;
use crate::status::sink::Sink;

pub struct DestroyArgs {
    pub stage: String,
    pub without_secrets: bool,
    pub with_state_bucket: bool,
    pub yes: bool,
}

pub async fn run(cli: &CliEnv, args: DestroyArgs, sink: &mut dyn Sink) -> Result<()> {
    let sdk = cli.sdk().await.clone();
    crate::image_build::check_aws_credentials(&sdk).await?;
    let (ctx, _) = load_context(cli, &args.stage)?;
    let prompt = Interaction::new(cli, args.yes);
    let options = DestroyOptions {
        with_secrets: !args.without_secrets,
        with_state_bucket: args.with_state_bucket,
    };
    let mut ops = AwsDestroy {
        sdk,
        ctx,
        prompt: Interaction::new(cli, args.yes),
    };
    destroy::run(&mut ops, &args.stage, options, &prompt, sink).await
}

/// container 関連のリソースだけを消す (Python 版 `pocket resource container destroy`)。
///
/// `pocket destroy` と同じ手順 (stack の削除完了待ち・共有 ECR の保護・CodeBuild・
/// log group の掃除) を使う。secret は `with_secrets` のときだけ消す
///
/// `container` を指定すると、その container だけを消す ([`destroy_one_container`])
pub async fn destroy_containers(
    cli: &CliEnv,
    stage: &str,
    container: Option<&str>,
    with_secrets: bool,
    yes: bool,
    sink: &mut dyn Sink,
) -> Result<()> {
    let sdk = cli.sdk().await.clone();
    let (ctx, _) = load_context(cli, stage)?;
    if ctx.container.is_empty() {
        sink.warning("container is not configured for this stage");
        return Ok(());
    }
    let mut ops = AwsDestroy {
        sdk,
        ctx,
        prompt: Interaction::new(cli, yes),
    };
    if let Some(name) = container {
        return ops
            .destroy_one_container(stage, name, with_secrets, sink)
            .await;
    }
    let facts = ops.container_facts().await?;
    let targets = destroy::container_targets(&ops.ctx, &facts, with_secrets);
    if targets.is_empty() {
        sink.warning("削除対象のリソースが見つかりません。");
        return Ok(());
    }
    sink.danger("以下のリソースを削除します:");
    for target in &targets {
        sink.info(&format!("  - {target}"));
    }
    sink.danger("この操作は取り消せません！");
    let question = format!("stage '{stage}' の Container リソースを削除しますか？");
    if !ops.prompt.confirm(&question, false)? {
        anyhow::bail!("Aborted!");
    }
    let mut steps = vec![
        Step::Containers,
        Step::LegacyContainers,
        Step::CodeBuild,
        Step::LogGroups,
    ];
    if with_secrets {
        steps.push(Step::Secrets);
    }
    for step in steps {
        ops.step(step, sink).await?;
    }
    Ok(())
}

struct AwsDestroy<'e> {
    sdk: Sdk,
    ctx: Context,
    prompt: Interaction<'e>,
}

/// stage が使う VPC (container 名の順、最後に `[rds]` の VPC。名前の重複を除く)。
///
/// VPC 内の container を全部外して `[rds]` / `[vpc]` だけを残した宣言でも、RDS の VPC が
/// 対象に入る
fn stage_vpcs(ctx: &Context) -> Vec<&VpcContext> {
    let mut names: Vec<&String> = ctx.container.keys().collect();
    names.sort();
    let container_vpcs = names
        .into_iter()
        .filter_map(|name| ctx.container.get(name).and_then(|c| c.vpc.as_ref()));
    let rds_vpc = ctx.rds.as_ref().and_then(|rds| rds.vpc.as_ref());
    let mut vpcs: Vec<&VpcContext> = Vec::new();
    for vpc in container_vpcs.chain(rds_vpc) {
        if !vpcs.iter().any(|known| known.name == vpc.name) {
            vpcs.push(vpc);
        }
    }
    vpcs
}

/// `name` の container が外部の VPC (manage = false) を使っていて、同じ VPC を使う container も
/// `[rds]` も他に無いとき、その VPC (この container を消すと、project はその VPC を使わなくなる)
fn last_external_vpc<'a>(ctx: &'a Context, name: &str) -> Option<&'a VpcContext> {
    let vpc = ctx.container.get(name)?.vpc.as_ref()?;
    if vpc.manage {
        return None;
    }
    let others = ctx
        .container
        .iter()
        .filter(|(other, _)| other.as_str() != name)
        .filter_map(|(_, c)| c.vpc.as_ref())
        .chain(ctx.rds.as_ref().and_then(|rds| rds.vpc.as_ref()));
    let mut others = others;
    if others.any(|other| other.name == vpc.name) {
        return None;
    }
    Some(vpc)
}

/// この VPC を使っている project (stack の `pocket:consumer:<slug>` のタグ)
fn consumers(description: Option<&StackDescription>) -> Vec<String> {
    description
        .map(|d| d.tags.as_slice())
        .unwrap_or_default()
        .iter()
        .filter_map(|(key, _)| key.strip_prefix("pocket:consumer:"))
        .map(str::to_string)
        .collect()
}

impl AwsDestroy<'_> {
    fn codebuild_names(&self) -> Result<Names> {
        let prefix = migrations::resource_prefix(&self.ctx)?;
        Ok(Names::new(
            &prefix,
            self.ctx.external_roles,
            &self.ctx.external_role_prefix,
        ))
    }

    fn general_region(&self) -> Result<&str> {
        let general = self.ctx.general.as_ref();
        Ok(&general.context("general context is not configured")?.region)
    }

    async fn role_exists(&self, iam: &aws_sdk_iam::Client, name: &str) -> Result<bool> {
        match iam.get_role().role_name(name).send().await {
            Ok(_) => Ok(true),
            Err(e) if has_code(&e, &["NoSuchEntity", "NoSuchEntityException"]) => Ok(false),
            Err(e) => Err(sdk_error(&format!("IAM get_role ({name})"), &e)),
        }
    }

    /// CodeBuild の project か role (今の名前・旧名) が在るか。container が無ければ見ない
    async fn codebuild_exists(&self) -> Result<bool> {
        if self.ctx.container.is_empty() || self.ctx.general.is_none() {
            return Ok(false);
        }
        let names = self.codebuild_names()?;
        let region = self.general_region()?;
        let response = self
            .sdk
            .client::<aws_sdk_codebuild::Client>(region)
            .batch_get_projects()
            .names(&names.project)
            .send()
            .await
            .map_err(|e| sdk_error("codebuild batch_get_projects", &e))?;
        if !response.projects().is_empty() {
            return Ok(true);
        }
        let iam = self.sdk.client::<aws_sdk_iam::Client>(region);
        Ok(self.role_exists(&iam, &names.role).await?
            || self.role_exists(&iam, &names.legacy_role).await?)
    }

    /// リソースが在るか (状態が NOEXIST でないか)
    async fn exists(&self, resource: &Resource<'_>, sink: &mut dyn Sink) -> Result<bool> {
        let mut evaluator = AwsEvaluator::new(&self.ctx, self.sdk.clone());
        Ok(evaluator.status(resource, sink).await? != ResourceStatus::NoExist)
    }

    async fn stack_exists(&self, region: &str, name: &str) -> Result<bool> {
        let stacks = AwsStacks { sdk: &self.sdk };
        let description = stacks.describe(region, name).await?;
        Ok(cfn_status(description.as_ref())? != ResourceStatus::NoExist)
    }

    /// container 関連の事実だけを集める (`pocket resource container destroy` 用)
    async fn container_facts(&self) -> Result<Facts> {
        let (sdk, ctx) = (&self.sdk, &self.ctx);
        let stacks = AwsStacks { sdk };
        let repos = AwsRepositories { sdk };
        let mut facts = Facts::default();
        let mut names: Vec<&String> = ctx.container.keys().collect();
        names.sort();
        for name in names {
            let c = ctx.container.get(name).expect("container");
            facts.containers.push(ContainerFact {
                name: name.clone(),
                ecr_exists: repos.exists(&c.region, &c.ecr_name).await?,
                ecr_name_overridden: c.ecr_name_overridden,
            });
        }
        if !ctx.container.is_empty() {
            facts.legacy_stack = migrations::legacy_container_stack_status(ctx, &stacks)
                .await?
                .is_some();
            facts.legacy_ecr = migrations::legacy_ecr_repo_exists(ctx, &repos).await?;
            facts.codebuild = self.codebuild_exists().await?;
        }
        Ok(facts)
    }

    async fn facts(&self, sink: &mut dyn Sink) -> Result<Facts> {
        let (sdk, ctx) = (&self.sdk, &self.ctx);
        let stacks = AwsStacks { sdk };
        let mut facts = self.container_facts().await?;
        if let Some(backup) = ctx.backup.as_ref() {
            let api = AwsBackup {
                sdk,
                region: &backup.region,
            };
            for plan in &backup.cleanup_plan_names {
                match api.find_plan_id(plan).await {
                    Ok(Some(_)) => facts.backup_plans.push(plan.clone()),
                    Ok(None) => {}
                    // 権限が無ければ「無し」として扱う (一覧の表示用)
                    Err(error) if is_access_denied(&error) => {
                        facts.backup_plans.clear();
                        break;
                    }
                    Err(error) => return Err(error),
                }
            }
        }
        if let Some(context) = ctx.dsql.as_ref() {
            facts.dsql = self.exists(&Resource::Dsql(context), sink).await?;
        }
        if let Some(rds) = ctx.rds.as_ref() {
            facts.rds = self.exists(&Resource::Rds(rds), sink).await?;
        }

        let efs_api = AwsEfs { sdk };
        for vpc in stage_vpcs(ctx) {
            if !vpc.manage {
                facts.vpcs.push(VpcFact::default());
                continue;
            }
            let name = vpc_stack::stack_name(vpc);
            let description = stacks.describe(&vpc.region, &name).await?;
            let efs_exists = match vpc.efs.as_ref() {
                Some(context) => efs::status(&efs_api, context).await? != ResourceStatus::NoExist,
                None => false,
            };
            facts.vpcs.push(VpcFact {
                manage: true,
                stack_exists: cfn_status(description.as_ref())? != ResourceStatus::NoExist,
                consumers: consumers(description.as_ref()),
                efs_exists,
            });
        }
        if let Some(context) = ctx.s3.as_ref() {
            let client = sdk.client::<aws_sdk_s3::Client>(&context.region);
            facts.s3 = s3::bucket_exists(&client, &context.bucket_name).await?;
        }
        Ok(facts)
    }

    async fn delete_log_group(&self, region: &str, name: &str) -> Result<bool> {
        let client = self.sdk.client::<aws_sdk_cloudwatchlogs::Client>(region);
        match client.delete_log_group().log_group_name(name).send().await {
            Ok(_) => Ok(true),
            Err(e) if has_code(&e, &["ResourceNotFoundException"]) => Ok(false),
            Err(e) => Err(sdk_error(&format!("logs delete_log_group ({name})"), &e)),
        }
    }

    /// container 1 つの、全 handler の log group を消す
    async fn delete_container_log_groups(
        &self,
        c: &ContainerContext,
        sink: &mut dyn Sink,
    ) -> Result<()> {
        for handler in c.handlers.values() {
            let name = &handler.log_group_name;
            if self.delete_log_group(&c.region, name).await? {
                sink.log(&format!("Deleted log group: {name}"));
            }
        }
        Ok(())
    }

    /// 宣言済みの container を 1 つだけ消す (`pocket resource container destroy --container`)。
    ///
    /// stack (削除の完了待ち・DELETE_FAILED のやり直し)・ECR・log group は全体の削除と同じ
    /// 手順を使う。他の container が使うもの (CodeBuild・project 共有の secret・旧形式の
    /// stack) には触らない。container の宣言を外すときは、宣言を残したままこれを実行し、
    /// 消えた後で宣言を外す
    async fn destroy_one_container(
        &self,
        stage: &str,
        name: &str,
        with_secrets: bool,
        sink: &mut dyn Sink,
    ) -> Result<()> {
        let Some(c) = self.ctx.container.get(name) else {
            let mut defined: Vec<&str> = self.ctx.container.keys().map(String::as_str).collect();
            defined.sort();
            anyhow::bail!(
                "container '{name}' は設定にありません。定義済み: {}\n\
                 宣言を外した後の container を消すときは、宣言を戻してから実行してください。",
                defined.join(", ")
            );
        };
        let (stacks, repos) = (
            AwsStacks { sdk: &self.sdk },
            AwsRepositories { sdk: &self.sdk },
        );
        let fact = ContainerFact {
            name: name.to_string(),
            ecr_exists: repos.exists(&c.region, &c.ecr_name).await?,
            ecr_name_overridden: c.ecr_name_overridden,
        };
        let store = destroy::own_secret_store(&self.ctx, name);
        sink.danger("以下のリソースを削除します:");
        for target in destroy::single_container_targets(&fact, store, with_secrets) {
            sink.info(&format!("  - {target}"));
        }
        sink.danger("この操作は取り消せません！");
        let question = format!("stage '{stage}' の container '{name}' を削除しますか？");
        if !self.prompt.confirm(&question, false)? {
            anyhow::bail!("Aborted!");
        }
        let wait = destroy::container_delete_wait();
        destroy::destroy_container(c, &stacks, &repos, wait, sink).await?;
        self.delete_container_log_groups(c, sink).await?;
        // 外部の VPC を使う最後の container だったら、consumer の印を外す (残すと、VPC の
        // 持ち主が VPC を消せない。宣言を外した後は stage 全体の destroy からも見えなくなる)
        if let Some(vpc) = last_external_vpc(&self.ctx, name) {
            let stack = vpc_stack::stack_name(vpc);
            let description = stacks.describe(&vpc.region, &stack).await?;
            if cfn_status(description.as_ref())? != ResourceStatus::NoExist {
                self.untag_external_vpc(vpc, description.as_ref(), sink)
                    .await?;
            }
        }
        if !with_secrets {
            return Ok(());
        }
        match store {
            OwnSecretStore::None => {}
            OwnSecretStore::Own(view) => {
                sink.log(&format!("Destroying secrets of container '{name}'..."));
                AwsSecretStore::new(self.sdk.clone())
                    .delete_all(view)
                    .await?;
                sink.success("Pocket managed secrets were deleted.");
            }
            OwnSecretStore::Shared(view) => sink.warning(&format!(
                "container '{name}' の secret の保存先 ({}) は、project 共有か他の container と\
                 同じため削除しません。",
                view.pocket_key
            )),
        }
        Ok(())
    }

    /// 外部の VPC (manage = false) の stack から、この project が使っている印
    /// (`pocket:consumer:<slug>` のタグ) を外す
    async fn untag_external_vpc(
        &self,
        vpc: &VpcContext,
        description: Option<&StackDescription>,
        sink: &mut dyn Sink,
    ) -> Result<()> {
        let Some(arn) = description
            .map(|d| d.stack_id.as_str())
            .filter(|arn| !arn.is_empty())
        else {
            return Ok(());
        };
        let slug = format!("{}-{}", self.ctx.stage, self.ctx.project_name);
        self.sdk
            .client::<aws_sdk_resourcegroupstagging::Client>(&vpc.region)
            .untag_resources()
            .resource_arn_list(arn)
            .tag_keys(format!("pocket:consumer:{slug}"))
            .send()
            .await
            .map_err(|e| sdk_error("tagging untag_resources", &e))?;
        sink.log("外部 VPC の consumer タグを削除しました。");
        Ok(())
    }

    async fn destroy_vpc(&self, sink: &mut dyn Sink) -> Result<()> {
        let sdk = &self.sdk;
        let stacks = AwsStacks { sdk };
        let efs_api = AwsEfs { sdk };
        for vpc in stage_vpcs(&self.ctx) {
            let name = vpc_stack::stack_name(vpc);
            let description = stacks.describe(&vpc.region, &name).await?;
            let stack_exists = cfn_status(description.as_ref())? != ResourceStatus::NoExist;
            if !vpc.manage {
                // 外部の VPC: この project が使っている印 (タグ) だけを外す
                if stack_exists {
                    self.untag_external_vpc(vpc, description.as_ref(), sink)
                        .await?;
                }
                continue;
            }
            let users = consumers(description.as_ref());
            if !users.is_empty() {
                sink.danger("VPC に consumer がいるため削除できません:");
                for user in users {
                    sink.info(&format!("  - {user}"));
                }
                continue;
            }
            let efs_exists = match vpc.efs.as_ref() {
                Some(context) => efs::status(&efs_api, context).await? != ResourceStatus::NoExist,
                None => false,
            };
            if stack_exists || efs_exists {
                sink.log("Destroying VPC...");
                let network = AwsVpcNetwork { sdk };
                parts::vpc_deploy(&stacks, &efs_api, &network)
                    .delete(vpc)
                    .await?;
                sink.success("VPC was destroyed.");
            }
        }
        Ok(())
    }

    async fn destroy_backup(&self, sink: &mut dyn Sink) -> Result<()> {
        let Some(backup) = self.ctx.backup.as_ref() else {
            return Ok(());
        };
        let api = AwsBackup {
            sdk: &self.sdk,
            region: &backup.region,
        };
        BackupDeploy { api: &api }.delete(backup, sink).await?;
        let targets = parts::backup_targets(&self.sdk, &self.ctx).await?;
        let points = AwsRecoveryPoints {
            sdk: &self.sdk,
            region: &backup.region,
            vault_name: &backup.vault_name,
            resource_arns: targets.into_values().collect(),
        };
        let declared = !backup.plans.is_empty();
        destroy::destroy_recovery_points(&points, declared, backup.deletable, &self.prompt, sink)
            .await
    }
}

fn is_access_denied(error: &anyhow::Error) -> bool {
    crate::aws_util::error_code(error) == Some("AccessDeniedException")
}

/// AWS Backup の recovery point (pocket が管理する vault の分だけ)
struct AwsRecoveryPoints<'a> {
    sdk: &'a Sdk,
    region: &'a str,
    vault_name: &'a str,
    /// 今ある cluster の ARN (消えた cluster の分は引けない)
    resource_arns: Vec<String>,
}

impl RecoveryPoints for AwsRecoveryPoints<'_> {
    async fn list(&self) -> Result<Option<Vec<String>>> {
        let client = self.sdk.client::<aws_sdk_backup::Client>(self.region);
        let mut arns = Vec::new();
        for resource_arn in &self.resource_arns {
            let mut pages = client
                .list_recovery_points_by_resource()
                .resource_arn(resource_arn)
                .into_paginator()
                .send();
            while let Some(page) = pages.next().await {
                let page = match page {
                    Ok(page) => page,
                    Err(e) if has_code(&e, &["AccessDeniedException"]) => return Ok(None),
                    Err(e) => return Err(sdk_error("backup list_recovery_points_by_resource", &e)),
                };
                // 利用者の vault に取った分は利用者の持ち物として扱い、消さない
                arns.extend(
                    page.recovery_points()
                        .iter()
                        .filter(|point| point.backup_vault_name() == Some(self.vault_name))
                        .filter_map(|point| point.recovery_point_arn().map(str::to_string)),
                );
            }
        }
        Ok(Some(arns))
    }

    async fn delete(&self, arn: &str) -> Result<()> {
        self.sdk
            .client::<aws_sdk_backup::Client>(self.region)
            .delete_recovery_point()
            .backup_vault_name(self.vault_name)
            .recovery_point_arn(arn)
            .send()
            .await
            .map_err(|e| sdk_error("backup delete_recovery_point", &e))?;
        Ok(())
    }
}

impl DestroyOps for AwsDestroy<'_> {
    async fn targets(
        &mut self,
        options: DestroyOptions,
        sink: &mut dyn Sink,
    ) -> Result<Vec<String>> {
        let facts = self.facts(sink).await?;
        Ok(destroy::targets(&self.ctx, &facts, options))
    }

    async fn step(&mut self, step: Step, sink: &mut dyn Sink) -> Result<()> {
        let (sdk, ctx) = (&self.sdk, &self.ctx);
        let stacks = AwsStacks { sdk };
        let repos = AwsRepositories { sdk };
        match step {
            Step::Inbound => {
                let aws = AwsInbound { sdk };
                let deploy = parts::inbound_deploy(&stacks, &aws);
                for inlet in ctx.inbound.values() {
                    deploy.delete(inlet).await?;
                }
                Ok(())
            }
            Step::InboundDomain => {
                let aws = AwsInboundDomain { sdk };
                let deploy = parts::inbound_domain_deploy(&stacks, &aws);
                for domain in ctx.inbound_domain.values() {
                    deploy.delete(domain).await?;
                }
                Ok(())
            }
            Step::CloudFrontAndAcm => {
                for (name, cf) in ctx.cloudfront.iter() {
                    let stack_name = cf_stack::cloudfront_stack_name(cf);
                    if self.stack_exists(&cf.region, &stack_name).await? {
                        sink.log(&format!("Destroying CloudFront '{name}'..."));
                        let (stacks, aws, store) = parts::cloudfront_env(sdk);
                        parts::cloudfront_deploy(&stacks, &aws, &store)
                            .delete(cf, sink)
                            .await?;
                        sink.success(&format!("CloudFront '{name}' was destroyed."));
                    }
                    let store = AwsSecretStore::new(sdk.clone());
                    let edge = EdgeDeploy {
                        stacks: &stacks,
                        store: &store,
                        waits: EdgeWaits::default(),
                    };
                    let acm = cf_stack::acm_stack_name(cf);
                    let has_domain = cf.domain.as_deref().is_some_and(|d| !d.is_empty());
                    if has_domain && self.stack_exists(EDGE_REGION, &acm).await? {
                        sink.log(&format!("Destroying CloudFront ACM '{name}'..."));
                        edge.acm_delete(cf, sink).await?;
                        sink.success(&format!("CloudFront ACM '{name}' was destroyed."));
                    }
                    // WebACL は distribution に付いている間は消せないので、distribution の後
                    let waf = cf_stack::waf_stack_name(cf);
                    if cf.waf.is_some() && self.stack_exists(EDGE_REGION, &waf).await? {
                        sink.log(&format!("Destroying CloudFront WAF '{name}'..."));
                        edge.waf_delete(&waf, sink).await?;
                        sink.success(&format!("CloudFront WAF '{name}' was destroyed."));
                    }
                }
                Ok(())
            }
            Step::Containers => {
                let mut names: Vec<&String> = ctx.container.keys().collect();
                names.sort();
                let wait = destroy::container_delete_wait();
                for name in names {
                    let c = ctx.container.get(name).expect("container");
                    destroy::destroy_container(c, &stacks, &repos, wait, sink).await?;
                }
                Ok(())
            }
            Step::LegacyContainers => {
                if ctx.container.is_empty() {
                    return Ok(());
                }
                let wait = WaitOptions::new(1800, 10);
                destroy::destroy_legacy_containers(ctx, &stacks, &repos, wait, sink).await?;
                // 旧命名の Lambda ({prefix}{handler}) が作った log group
                let region = self.general_region()?;
                let prefix = migrations::resource_prefix(ctx)?;
                let mut keys: Vec<&String> = ctx
                    .container
                    .values()
                    .flat_map(|c| c.handlers.keys())
                    .collect();
                keys.sort();
                keys.dedup();
                for key in keys {
                    let name = format!("/aws/lambda/{prefix}{key}");
                    if self.delete_log_group(region, &name).await? {
                        sink.log(&format!("Deleted legacy log group: {name}"));
                    }
                }
                Ok(())
            }
            Step::CodeBuild => {
                if ctx.container.is_empty() || ctx.general.is_none() {
                    return Ok(());
                }
                let names = self.codebuild_names()?;
                let region = self.general_region()?;
                if self.codebuild_exists().await? {
                    sink.log("Destroying CodeBuild resources...");
                    let codebuild = sdk.client::<aws_sdk_codebuild::Client>(region);
                    match codebuild.delete_project().name(&names.project).send().await {
                        Ok(_) => {}
                        Err(e) if has_code(&e, &["ResourceNotFoundException"]) => {}
                        Err(e) => return Err(sdk_error("codebuild delete_project", &e)),
                    }
                    // external の role は利用者の持ち物なので消さない
                    if !ctx.external_roles {
                        let iam = sdk.client::<aws_sdk_iam::Client>(region);
                        super::iam::delete_role(&iam, &names.role, &[]).await?;
                        super::iam::delete_role(&iam, &names.legacy_role, &[]).await?;
                    }
                    sink.success("CodeBuild resources were deleted.");
                }
                // CodeBuild が build のときに作る log group (CloudFormation の外)。project と
                // role が既に無くても消す (前の版の destroy が残したものを、再実行で消せる)
                let log_group = format!("/aws/codebuild/{}", names.project);
                if self.delete_log_group(region, &log_group).await? {
                    sink.log(&format!("Deleted log group: {log_group}"));
                }
                Ok(())
            }
            Step::LogGroups => {
                for c in ctx.container.values() {
                    self.delete_container_log_groups(c, sink).await?;
                }
                Ok(())
            }
            Step::Secrets => {
                if ctx.container.is_empty() {
                    return Ok(());
                }
                let mut names: Vec<&String> = ctx.container.keys().collect();
                names.sort();
                let views: Vec<_> = std::iter::once(ctx.secrets.as_ref())
                    .chain(
                        names
                            .iter()
                            .map(|name| ctx.container.get(name).and_then(|c| c.secrets.as_ref())),
                    )
                    .flatten()
                    .collect();
                if views.is_empty() {
                    return Ok(());
                }
                sink.log("Destroying pocket managed secrets...");
                let store = AwsSecretStore::new(sdk.clone());
                for view in views {
                    store.delete_all(view).await?;
                }
                sink.success("Pocket managed secrets were deleted.");
                Ok(())
            }
            Step::Backup => self.destroy_backup(sink).await,
            Step::Dsql => {
                let Some(context) = ctx.dsql.as_ref() else {
                    return Ok(());
                };
                if !self.exists(&Resource::Dsql(context), sink).await? {
                    return Ok(());
                }
                sink.log("Destroying DSQL cluster...");
                let (api, values) = (dsql::AwsDsql { sdk }, AwsStoredValues { sdk });
                parts::dsql_deploy(&api, &values)
                    .delete(context, sink)
                    .await
            }
            Step::Rds => {
                let Some(rds) = ctx.rds.as_ref() else {
                    return Ok(());
                };
                if !self.exists(&Resource::Rds(rds), sink).await? {
                    return Ok(());
                }
                sink.log("Destroying RDS Aurora cluster...");
                let (aws, stacks, values) = parts::rds_env(sdk, &rds.region);
                parts::rds_deploy(&aws, &stacks, &values)
                    .delete(rds, sink)
                    .await?;
                sink.success("RDS Aurora cluster was destroyed. Final snapshot was created.");
                Ok(())
            }
            Step::Vpc => self.destroy_vpc(sink).await,
            Step::CloudFrontKeys => {
                for (name, cf) in ctx.cloudfront.iter() {
                    if cf.signing_key.as_deref().is_none_or(str::is_empty) {
                        continue;
                    }
                    let stack_name = cf_stack::keys_stack_name(cf);
                    if !self.stack_exists(&cf.region, &stack_name).await? {
                        continue;
                    }
                    sink.log(&format!("Destroying CloudFrontKeys '{name}'..."));
                    let store = AwsSecretStore::new(sdk.clone());
                    let edge = EdgeDeploy {
                        stacks: &stacks,
                        store: &store,
                        waits: EdgeWaits::default(),
                    };
                    edge.keys_delete(cf, sink).await?;
                    sink.success(&format!("CloudFrontKeys '{name}' was destroyed."));
                }
                Ok(())
            }
            Step::S3 => {
                let Some(context) = ctx.s3.as_ref() else {
                    return Ok(());
                };
                let client = sdk.client::<aws_sdk_s3::Client>(&context.region);
                if !s3::bucket_exists(&client, &context.bucket_name).await? {
                    return Ok(());
                }
                sink.log("Destroying S3 bucket...");
                s3::delete_bucket_with_contents(&client, &context.bucket_name).await?;
                sink.success("S3 bucket was deleted.");
                Ok(())
            }
            Step::ExternalDatabases => {
                for warning in destroy::external_database_warnings(ctx) {
                    sink.warning(&warning);
                }
                Ok(())
            }
            Step::StateBucket => {
                sink.log("Destroying state bucket...");
                StateStore::new(sdk, ctx)?.delete_bucket().await?;
                sink.success("State bucket was deleted.");
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deploy::stacks::fake::FakeStacks;
    use crate::stack::testing::vector_context;

    #[test]
    fn test_consumers_come_from_stack_tags() {
        let mut description = FakeStacks::description("CREATE_COMPLETE", "h", &[]);
        description.tags.push((
            "pocket:consumer:dev-other".to_string(),
            "deployed".to_string(),
        ));
        description
            .tags
            .push(("pocket:sharable".to_string(), "true".to_string()));
        assert_eq!(consumers(Some(&description)), ["dev-other"]);
        assert!(consumers(None).is_empty());
    }

    #[test]
    fn test_stage_vpcs_are_unique_by_name() {
        let ctx = vector_context("example/example-dsql.sandbox");
        let vpcs = stage_vpcs(&ctx);
        let mut names: Vec<&str> = vpcs.iter().map(|vpc| vpc.name.as_str()).collect();
        let before = names.len();
        names.dedup();
        assert_eq!(names.len(), before);
    }
    #[test]
    fn test_stage_vpcs_include_rds_vpc_without_containers() {
        // VPC 内の container を外して [rds] / [vpc] だけが残る宣言 (撤去の途中) でも、
        // stage 全体の destroy が VPC を対象にする
        let mut ctx = vector_context("toml/rds.dev");
        let with_container: Vec<String> = stage_vpcs(&ctx).iter().map(|v| v.name.clone()).collect();
        assert_eq!(with_container.len(), 1);
        ctx.container.0.clear();
        let alone: Vec<String> = stage_vpcs(&ctx).iter().map(|v| v.name.clone()).collect();
        assert_eq!(alone, with_container);
        ctx.rds = None;
        assert!(stage_vpcs(&ctx).is_empty());
    }
    #[test]
    fn test_last_external_vpc_only_when_nothing_else_uses_it() {
        // 外部の VPC を container と [rds] が使う: container を消しても RDS が使い続ける
        let ctx = vector_context("toml/rds_external_vpc.dev");
        let name = ctx.container.keys().next().unwrap().clone();
        let vpc = ctx.container.get(&name).unwrap().vpc.clone().expect("vpc");
        assert!(!vpc.manage);
        assert!(last_external_vpc(&ctx, &name).is_none());

        // RDS が無ければ、最後の利用者
        let mut alone = ctx.clone();
        alone.rds = None;
        let last = last_external_vpc(&alone, &name).expect("最後の利用者");
        assert_eq!(last.name, vpc.name);

        // 同じ VPC を使う container が他にあれば外さない
        let mut two = alone.clone();
        let mut other = two.container.get(&name).unwrap().clone();
        other.name = "other".to_string();
        two.container.insert("other", other);
        assert!(last_external_vpc(&two, &name).is_none());

        // pocket が管理する VPC・VPC を使わない container・宣言に無い名前は対象外
        let managed = vector_context("toml/rds.dev");
        let name = managed.container.keys().next().unwrap().clone();
        let mut managed_alone = managed.clone();
        managed_alone.rds = None;
        assert!(last_external_vpc(&managed_alone, &name).is_none());
        assert!(last_external_vpc(&alone, "nope").is_none());
    }
}
