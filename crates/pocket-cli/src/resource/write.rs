//! `pocket resource` の書き込み (Python 版の create / update / destroy、container の
//! secret・env 操作、cloudfront の upload / prune)。
//!
//! 操作の本体は `deploy/` の部品 (`pocket deploy` / `destroy` と同じ実装) を使い、
//! ここは対象の選択・状態による分岐・確認・文言だけを持つ。確認の有無と `-y` の扱いは
//! Python 版と同じ (vpc / s3 / rds / dsql の destroy と delete-pocket-managed は `-y` を
//! 持たず、常に聞く)

use std::collections::BTreeMap;

use anyhow::{bail, Context as _, Result};
use magic_pocket_settings::context::{CloudFrontContext, Context, RouteContext};

use super::container::{fresh_secrets, lambda_env, target_handlers};
use super::{resolve_container, ContainerTarget, EdgeTarget, VpcTarget};
use crate::aws_util::sdk_error;
use crate::cli_env::CliEnv;
use crate::context::{load_context, load_context_read_only};
use crate::deploy::backup::{AwsBackup, BackupDeploy};
use crate::deploy::dsql::AwsDsql;
use crate::deploy::edge::{EdgeDeploy, EdgeWaits, EDGE_REGION};
use crate::deploy::inbound::AwsInbound;
use crate::deploy::inbound_domain::AwsInboundDomain;
use crate::deploy::interaction::{Interaction, Prompt};
use crate::deploy::lambda::{AwsLambda, LambdaApi};
use crate::deploy::mediator::{ErrorLevel, Mediator};
use crate::deploy::origin_verify_migration;
use crate::deploy::parts::{
    cloudfront_deploy, cloudfront_env, dsql_deploy, inbound_deploy, inbound_domain_deploy,
    rds_deploy, rds_env, vpc_deploy, vpc_env, Env,
};
use crate::deploy::s3::{delete_bucket_with_contents, BucketWriter, CreateRetry};
use crate::deploy::secret_store::{read_managed, AwsSecretStore, SecretStore};
use crate::deploy::stacks::{AwsStacks, Stacks};
use crate::deploy::stored_value::AwsStoredValues;
use crate::deploy::upload::{local_files, s3_prefix, Uploader};
use crate::stack::cloudfront as cf_stack;
use crate::stack::ops::{cfn_status, stack_outputs, ResourceStatus, StackApi, StackDescription};
use crate::stack::vpc::stack_name as vpc_stack_name;
use crate::status::aws::AwsEvaluator;
use crate::status::report::Evaluator;
use crate::status::resource::Resource;
use crate::status::sink::Sink;

/// 確認 (`-y` なら聞かない)。断られたら Python の `click.confirm(abort=True)` と同じく中止
fn confirm(cli: &CliEnv, text: &str, yes: bool) -> Result<()> {
    if !(Interaction::new(cli, yes)).confirm(text, false)? {
        bail!("Aborted!");
    }
    Ok(())
}

// ---- vpc ----

/// VPC の状態 (stack の状態と template の同期)
async fn vpc_status(
    sdk: &crate::aws_util::Sdk,
    vpc: &magic_pocket_settings::context::VpcContext,
) -> Result<ResourceStatus> {
    let description = crate::stack::ops::CfnClient::new(sdk, &vpc.region)
        .describe(&vpc_stack_name(vpc))
        .await?;
    let status = cfn_status(description.as_ref())?;
    if status != ResourceStatus::Completed {
        return Ok(status);
    }
    let template = crate::status::aws::vpc_template(sdk, vpc).await?;
    crate::stack::ops::stack_status(description.as_ref(), &template)
}

pub async fn vpc_create(cli: &CliEnv, target: &VpcTarget, sink: &mut dyn Sink) -> Result<()> {
    let vpc = super::vpc::vpc_context(cli, target)?;
    if !vpc.manage {
        sink.danger("外部 VPC は他で管理されています。");
        return Ok(());
    }
    let sdk = cli.sdk().await.clone();
    if vpc_status(&sdk, &vpc).await? != ResourceStatus::NoExist {
        sink.warning("AWS vpc is already created.");
        return Ok(());
    }
    let (stacks, efs, network) = vpc_env(&sdk);
    vpc_deploy(&stacks, &efs, &network).create(&vpc).await?;
    sink.success("Created: vpc");
    Ok(())
}

pub async fn vpc_update(cli: &CliEnv, target: &VpcTarget, sink: &mut dyn Sink) -> Result<()> {
    let vpc = super::vpc::vpc_context(cli, target)?;
    if !vpc.manage {
        sink.danger("外部 VPC は他で管理されています。");
        return Ok(());
    }
    let sdk = cli.sdk().await.clone();
    match vpc_status(&sdk, &vpc).await? {
        ResourceStatus::NoExist => sink.warning("vpc has not created yet."),
        ResourceStatus::Failed => sink.danger("vpc has failed. Please check console."),
        ResourceStatus::Progress => sink.warning("vpc is updating. Please wait."),
        _ => {
            let (stacks, efs, network) = vpc_env(&sdk);
            vpc_deploy(&stacks, &efs, &network).update(&vpc).await?;
        }
    }
    Ok(())
}

pub async fn vpc_destroy(cli: &CliEnv, target: &VpcTarget, sink: &mut dyn Sink) -> Result<()> {
    let vpc = super::vpc::vpc_context(cli, target)?;
    if !vpc.manage {
        sink.danger("外部 VPC は他で管理されています。");
        return Ok(());
    }
    let sdk = cli.sdk().await.clone();
    let description = crate::stack::ops::CfnClient::new(&sdk, &vpc.region)
        .describe(&vpc_stack_name(&vpc))
        .await?;
    let consumers: Vec<String> = description
        .as_ref()
        .map(|d| d.tags.as_slice())
        .unwrap_or_default()
        .iter()
        .filter_map(|(key, _)| key.strip_prefix("pocket:consumer:"))
        .map(str::to_string)
        .collect();
    if !consumers.is_empty() {
        sink.danger("VPC に consumer がいるため削除できません:");
        for consumer in &consumers {
            sink.info(&format!("  - {consumer}"));
        }
        return Ok(());
    }
    let has_stack = cfn_status(description.as_ref())? != ResourceStatus::NoExist;
    let (stacks, efs, network) = vpc_env(&sdk);
    let has_efs = match vpc.efs.as_ref() {
        Some(context) => {
            crate::deploy::efs::status(&efs, context).await? != ResourceStatus::NoExist
        }
        None => false,
    };
    if !has_stack && !has_efs {
        sink.warning("No VPC resources found.");
        return Ok(());
    }
    confirm(cli, "VPC を削除しますか？", false)?;
    vpc_deploy(&stacks, &efs, &network).delete(&vpc).await?;
    sink.success("VPC was destroyed.");
    Ok(())
}

// ---- container ----

fn container<'c>(
    cli: &CliEnv,
    context: &'c Context,
    target: &ContainerTarget,
) -> Result<&'c magic_pocket_settings::context::ContainerContext> {
    if context.container.is_empty() {
        bail!("container is not configured for this stage");
    }
    resolve_container(cli, context, target.container.as_deref())
}

async fn container_status(
    context: &Context,
    sdk: &crate::aws_util::Sdk,
    c: &magic_pocket_settings::context::ContainerContext,
    sink: &mut dyn Sink,
) -> Result<ResourceStatus> {
    AwsEvaluator::new(context, sdk.clone())
        .status(&Resource::Container(c), sink)
        .await
}

pub async fn container_create(
    cli: &CliEnv,
    target: &ContainerTarget,
    sink: &mut dyn Sink,
) -> Result<()> {
    let stage = &target.stage.stage;
    let sdk = cli.sdk().await.clone();
    let (context, toml_dir) = load_context(cli, stage)?;
    let c = container(cli, &context, target)?;
    origin_verify_migration::check(&sdk, &context, stage).await?;
    if container_status(&context, &sdk, c, sink).await? != ResourceStatus::NoExist {
        sink.warning("AWS lambda container is already created.");
        return Ok(());
    }
    let env = Env::new(cli, &sdk, &context, &toml_dir).await?;
    let aws = env.aws();
    env.deploy(&aws)
        .create(&context, &c.name, sink, || Ok(load_context(cli, stage)?.0))
        .await?;
    sink.success("Created: lambda");
    Ok(())
}

pub async fn container_update(
    cli: &CliEnv,
    target: &ContainerTarget,
    sink: &mut dyn Sink,
) -> Result<()> {
    let stage = &target.stage.stage;
    let sdk = cli.sdk().await.clone();
    let (context, toml_dir) = load_context(cli, stage)?;
    let c = container(cli, &context, target)?;
    origin_verify_migration::check(&sdk, &context, stage).await?;
    match container_status(&context, &sdk, c, sink).await? {
        ResourceStatus::NoExist => sink.warning("AWS lambda has not created yet."),
        ResourceStatus::Failed => sink.danger("AWS lambda has failed. Please check console."),
        ResourceStatus::Progress => sink.warning("AWS lambda is updating. Please wait."),
        _ => {
            let env = Env::new(cli, &sdk, &context, &toml_dir).await?;
            let aws = env.aws();
            env.deploy(&aws)
                .update(&context, &c.name, sink, || Ok(load_context(cli, stage)?.0))
                .await?;
        }
    }
    Ok(())
}

/// 反映する環境変数 (今の値に secret の最新値を重ねる) と、値が変わる key
fn reloaded_env(
    current: &BTreeMap<String, String>,
    fresh: &BTreeMap<String, String>,
) -> (BTreeMap<String, String>, Vec<String>) {
    let mut env = current.clone();
    env.extend(fresh.iter().map(|(k, v)| (k.clone(), v.clone())));
    let changed = super::container::drift_keys(current, fresh);
    (env, changed)
}

pub async fn reload_env(
    cli: &CliEnv,
    target: &ContainerTarget,
    handler: Option<&str>,
    sink: &mut dyn Sink,
) -> Result<()> {
    let stage = &target.stage.stage;
    let (context, _) = load_context(cli, stage)?;
    if context.container.is_empty() {
        bail!("[container.<name>] が設定されていません");
    }
    let c = resolve_container(cli, &context, target.container.as_deref())?;
    let fresh = fresh_secrets(cli, stage, &c.name).await?;
    if fresh.is_empty() {
        sink.warning("secrets が宣言されていません。何もしません。");
        return Ok(());
    }
    let sdk = cli.sdk().await.clone();
    let client = sdk.client::<aws_sdk_lambda::Client>(&c.region);
    let lambda = AwsLambda::new(&sdk, &c.region);
    for name in target_handlers(c, handler)? {
        let function_name = &c.handlers.get(&name).expect("handler").function_name;
        let current = lambda_env(&client, function_name).await?;
        let (env, changed) = reloaded_env(&current, &fresh);
        if env == current {
            sink.info(&format!("[{name}] 差分なし (handler 内 env は既に最新)"));
            continue;
        }
        lambda.update_environment(function_name, &env).await?;
        sink.success(&format!(
            "[{name}] env を更新しました ({}/{} 秘密値を反映、warm container は再生成)",
            changed.len(),
            fresh.len()
        ));
        for key in &changed {
            sink.log(&format!("  - {key}"));
        }
    }
    Ok(())
}

/// shared store + 名前順の各 container store (Python の `_secrets_views`)
fn secrets_views(
    context: &Context,
) -> Vec<(&str, &magic_pocket_settings::context::SecretsContext)> {
    let mut views = Vec::new();
    if let Some(shared) = context.secrets.as_ref() {
        views.push(("shared", shared));
    }
    let mut names: Vec<&String> = context.container.keys().collect();
    names.sort();
    for name in names {
        if let Some(sc) = context.container.get(name).and_then(|c| c.secrets.as_ref()) {
            views.push((name.as_str(), sc));
        }
    }
    views
}

pub async fn create_pocket_managed(cli: &CliEnv, stage: &str, sink: &mut dyn Sink) -> Result<()> {
    let (context, _) = load_context(cli, stage)?;
    if secrets_views(&context).is_empty() {
        sink.warning("secrets is not configured for this stage");
        return Ok(());
    }
    let sdk = cli.sdk().await.clone();
    let store = AwsSecretStore::new(sdk);
    Mediator {
        ctx: &context,
        store: &store,
    }
    .create_pocket_managed_secrets(sink, ErrorLevel::Warning)
    .await
}

pub async fn delete_pocket_managed(cli: &CliEnv, stage: &str, sink: &mut dyn Sink) -> Result<()> {
    let (context, _) = load_context(cli, stage)?;
    let views = secrets_views(&context);
    if views.is_empty() {
        sink.warning("secrets is not configured");
        return Ok(());
    }
    let sdk = cli.sdk().await.clone();
    let mut existing = Vec::new();
    for (label, sc) in &views {
        if sc.managed.is_empty() {
            continue;
        }
        let stored = read_managed(&sdk, sc, true).await?.unwrap_or_default();
        for key in sc.managed.keys().filter(|key| stored.contains_key(*key)) {
            existing.push(format!("{key} ({label})"));
        }
    }
    // Python 版と同じく、作られた secret が無ければ確認せずに削除へ進む (消すものは無い)
    if existing.is_empty() {
        sink.warning("No pocket managed secets are created yet.");
    } else {
        sink.warning("You are deleting pocket managed secrets.");
        sink.info("Deleting secrets:");
        for key in &existing {
            sink.info(&format!(" - {key}"));
        }
        sink.danger("This data cannot be restored!");
        confirm(
            cli,
            "Do you realy want to delete pocket managed secrets?",
            false,
        )?;
    }
    let store = AwsSecretStore::new(sdk);
    for (_, sc) in &views {
        store.delete_all(sc).await?;
    }
    Ok(())
}

// ---- s3 ----

pub async fn s3_create(cli: &CliEnv, stage: &str, sink: &mut dyn Sink) -> Result<()> {
    let (context, _) = load_context(cli, stage)?;
    let Some(s3) = context.s3.as_ref() else {
        bail!("s3 is not configured for this stage");
    };
    let sdk = cli.sdk().await.clone();
    let client = sdk.client::<aws_sdk_s3::Client>(&s3.region);
    let writer = BucketWriter {
        client: &client,
        s3,
        cloudfront: &context.cloudfront,
        retry: CreateRetry::default(),
    };
    if writer.exists().await? {
        writer.update(sink).await?;
        sink.success(&format!(
            "Reconciled: bucket {} (PAB / CORS / versioning / lifecycle)",
            s3.bucket_name
        ));
    } else {
        writer.create(sink).await?;
        sink.success(&format!("Created: bucket {}", s3.bucket_name));
    }
    Ok(())
}

pub async fn s3_destroy(cli: &CliEnv, stage: &str, sink: &mut dyn Sink) -> Result<()> {
    let (context, _) = load_context(cli, stage)?;
    let Some(s3) = context.s3.as_ref() else {
        bail!("s3 is not configured for this stage");
    };
    let sdk = cli.sdk().await.clone();
    let client = sdk.client::<aws_sdk_s3::Client>(&s3.region);
    if !crate::deploy::s3::bucket_exists(&client, &s3.bucket_name).await? {
        sink.warning("No S3 bucket found.");
        return Ok(());
    }
    sink.danger("S3バケットの全データが失われます。");
    confirm(
        cli,
        &format!("バケット '{}' を削除しますか？", s3.bucket_name),
        false,
    )?;
    delete_bucket_with_contents(&client, &s3.bucket_name).await?;
    sink.success("S3 bucket was deleted.");
    Ok(())
}

// ---- rds / dsql ----

pub async fn rds_destroy(cli: &CliEnv, stage: &str, sink: &mut dyn Sink) -> Result<()> {
    let (context, _) = load_context(cli, stage)?;
    let Some(rds) = context.rds.as_ref() else {
        bail!("rds is not configured for this stage");
    };
    let sdk = cli.sdk().await.clone();
    let status = AwsEvaluator::new(&context, sdk.clone())
        .status(&Resource::Rds(rds), sink)
        .await?;
    let exists = status != ResourceStatus::NoExist;
    if exists {
        confirm(
            cli,
            &format!(
                "RDS Aurora クラスター '{}' を削除しますか？ \
                 (RDS 用の backup plan / selection も削除します)",
                rds.cluster_identifier
            ),
            false,
        )?;
    }
    // plan / selection は cluster より先に消す (`pocket destroy` と同じ順)。recovery point と
    // vault、DSQL の plan と共有するサービスロールは残す。cluster が既に無いときも消す
    // (権限が無くて plan を消せなかった後の再実行・plan を消さなかった版で cluster を
    // 消した後に、残った plan を片付けられるようにする)
    if let Some(backup) = context.backup.as_ref() {
        let api = AwsBackup {
            sdk: &sdk,
            region: &backup.region,
        };
        BackupDeploy { api: &api }
            .delete_rds_plans(backup, sink)
            .await?;
    }
    if !exists {
        sink.info("RDS cluster does not exist.");
        return Ok(());
    }
    let (aws, stacks, values) = rds_env(&sdk, &rds.region);
    rds_deploy(&aws, &stacks, &values).delete(rds, sink).await?;
    sink.success("RDS Aurora cluster was destroyed. Final snapshot was created.");
    Ok(())
}

pub async fn dsql_destroy(cli: &CliEnv, stage: &str, sink: &mut dyn Sink) -> Result<()> {
    let (context, _) = load_context(cli, stage)?;
    let Some(dsql) = context.dsql.as_ref() else {
        bail!("dsql is not configured for this stage");
    };
    let sdk = cli.sdk().await.clone();
    let status = AwsEvaluator::new(&context, sdk.clone())
        .status(&Resource::Dsql(dsql), sink)
        .await?;
    if status == ResourceStatus::NoExist {
        sink.info("DSQL cluster does not exist.");
        return Ok(());
    }
    confirm(
        cli,
        &format!("DSQL クラスター '{}' を削除しますか？", dsql.tag_name),
        false,
    )?;
    let (api, values) = (AwsDsql { sdk: &sdk }, AwsStoredValues { sdk: &sdk });
    dsql_deploy(&api, &values).delete(dsql, sink).await
}

// ---- cloudfront ----

/// 対象の cloudfront (Python の `get_cloudfront_resources`)
fn cloudfronts<'c>(context: &'c Context, name: Option<&str>) -> Result<Vec<&'c CloudFrontContext>> {
    if context.cloudfront.is_empty() {
        bail!("cloudfront is not configured for this stage");
    }
    match name.filter(|n| !n.is_empty()) {
        Some(name) => match context.cloudfront.get(name) {
            Some(cf) => Ok(vec![cf]),
            None => bail!("cloudfront '{name}' is not configured"),
        },
        None => Ok(context.cloudfront.values().collect()),
    }
}

pub async fn cloudfront_create(
    cli: &CliEnv,
    target: &EdgeTarget,
    sink: &mut dyn Sink,
) -> Result<()> {
    let (context, _) = load_context(cli, &target.stage.stage)?;
    let sdk = cli.sdk().await.clone();
    let (stacks, aws, store) = cloudfront_env(&sdk);
    let deploy = cloudfront_deploy(&stacks, &aws, &store);
    for cf in cloudfronts(&context, target.name.as_deref())? {
        sink.info(&format!("[{}]", cf.name));
        deploy.update(&context, &cf.name, sink).await?;
    }
    sink.success("cloudfront store was created");
    Ok(())
}

pub async fn cloudfront_update(
    cli: &CliEnv,
    target: &EdgeTarget,
    sink: &mut dyn Sink,
) -> Result<()> {
    let (context, _) = load_context(cli, &target.stage.stage)?;
    let sdk = cli.sdk().await.clone();
    let (stacks, aws, store) = cloudfront_env(&sdk);
    let deploy = cloudfront_deploy(&stacks, &aws, &store);
    for cf in cloudfronts(&context, target.name.as_deref())? {
        sink.info(&format!("[{}]", cf.name));
        let name = crate::stack::cloudfront::cloudfront_stack_name(cf);
        let description = crate::stack::ops::CfnClient::new(&sdk, &cf.region)
            .describe(&name)
            .await?;
        match cfn_status(description.as_ref())? {
            ResourceStatus::NoExist => sink.warning("CloudFront resource has not created yet."),
            ResourceStatus::Failed => {
                sink.danger("CloudFront resource creation has failed. Please check console.")
            }
            ResourceStatus::Progress => sink.warning("CloudFront is updating. Please wait."),
            _ => deploy.update(&context, &cf.name, sink).await?,
        }
    }
    Ok(())
}

pub async fn cloudfront_destroy(
    cli: &CliEnv,
    target: &EdgeTarget,
    yes: bool,
    sink: &mut dyn Sink,
) -> Result<()> {
    let stage = &target.stage.stage;
    // Python 版と同じく、対象を確かめる前に聞く
    confirm(
        cli,
        &format!("stage '{stage}' の CloudFront distribution を削除しますか？"),
        yes,
    )?;
    let (context, _) = load_context(cli, stage)?;
    let sdk = cli.sdk().await.clone();
    let (stacks, aws, store) = cloudfront_env(&sdk);
    let deploy = cloudfront_deploy(&stacks, &aws, &store);
    for cf in cloudfronts(&context, target.name.as_deref())? {
        sink.info(&format!("[{}]", cf.name));
        deploy.delete(cf, sink).await?;
    }
    sink.success("cloudfront store was deleted successfully.");
    Ok(())
}

pub async fn cloudfront_upload(
    cli: &CliEnv,
    target: &EdgeTarget,
    skip_build: bool,
    sink: &mut dyn Sink,
) -> Result<()> {
    let (context, toml_dir) = load_context(cli, &target.stage.stage)?;
    let sdk = cli.sdk().await.clone();
    let (stacks, aws, store) = cloudfront_env(&sdk);
    let deploy = cloudfront_deploy(&stacks, &aws, &store);
    for cf in cloudfronts(&context, target.name.as_deref())? {
        if cf.uploadable_routes.is_empty() {
            sink.info(&format!(
                "[{}] アップロード対象のルートがありません",
                cf.name
            ));
            continue;
        }
        sink.info(&format!("[{}] アップロード開始", cf.name));
        let distribution_id = deploy.distribution_id(cf).await?;
        let client = sdk.client::<aws_sdk_s3::Client>(&cf.s3_region);
        let uploader = Uploader {
            sdk: &sdk,
            client: &client,
            cf,
            project_dir: &toml_dir,
        };
        let routes: Vec<&RouteContext> = cf.uploadable_routes.iter().collect();
        uploader
            .upload(&routes, skip_build, &distribution_id, sink)
            .await?;
    }
    sink.success("アップロード完了");
    Ok(())
}

/// route の S3 prefix 配下で、ローカルの upload_dir に無い key (旧版)。昇順
fn stale_keys(existing: &[String], local: &BTreeMap<String, std::path::PathBuf>) -> Vec<String> {
    let mut keys: Vec<String> = existing
        .iter()
        .filter(|key| !local.contains_key(*key))
        .cloned()
        .collect();
    keys.sort();
    keys
}

async fn list_keys(client: &aws_sdk_s3::Client, bucket: &str, prefix: &str) -> Result<Vec<String>> {
    let mut keys = Vec::new();
    let mut pages = client
        .list_objects_v2()
        .bucket(bucket)
        .prefix(prefix)
        .into_paginator()
        .send();
    while let Some(page) = pages.next().await {
        let page = page.map_err(|e| sdk_error("s3 list_objects_v2", &e))?;
        keys.extend(
            page.contents()
                .iter()
                .filter_map(|o| o.key().map(str::to_string)),
        );
    }
    Ok(keys)
}

pub async fn cloudfront_prune(
    cli: &CliEnv,
    target: &EdgeTarget,
    path_pattern: Option<&str>,
    dry_run: bool,
    yes: bool,
    sink: &mut dyn Sink,
) -> Result<()> {
    let (context, toml_dir) = load_context(cli, &target.stage.stage)?;
    let mut targets: Vec<(&CloudFrontContext, aws_sdk_s3::Client, Vec<String>)> = Vec::new();
    let mut matched = false;
    for cf in cloudfronts(&context, target.name.as_deref())? {
        let client = cli.static_s3(&cf.s3_region).await;
        for route in &cf.uploadable_routes {
            if path_pattern.is_some_and(|p| p != route.path_pattern) {
                continue;
            }
            matched = true;
            let prefix = s3_prefix(route);
            let upload_dir = route.upload_dir.as_deref().unwrap_or_default();
            let local = local_files(&toml_dir.join(upload_dir), &prefix)?;
            let existing = list_keys(&client, &cf.bucket_name, &format!("{prefix}/")).await?;
            let keys = stale_keys(&existing, &local);
            let pattern = if route.path_pattern.is_empty() {
                "/*"
            } else {
                route.path_pattern.as_str()
            };
            sink.info(&format!("[{}] {pattern}: 旧版 {} 件", cf.name, keys.len()));
            for key in &keys {
                sink.log(&format!("  s3://{}/{key}", cf.bucket_name));
            }
            if !keys.is_empty() {
                targets.push((cf, client.clone(), keys));
            }
        }
    }
    if let (Some(pattern), false) = (path_pattern, matched) {
        bail!(
            "route '{pattern}' はアップロード対象 (build / upload_dir を持つ route) にありません"
        );
    }
    let total: usize = targets.iter().map(|(_, _, keys)| keys.len()).sum();
    if total == 0 {
        sink.success("削除対象の旧版はありません");
        return Ok(());
    }
    if dry_run {
        sink.info(&format!("--dry-run のため削除しません ({total} 件)"));
        return Ok(());
    }
    confirm(cli, &format!("上記 {total} 件を削除しますか？"), yes)?;
    for (cf, client, keys) in &targets {
        for key in keys {
            client
                .delete_object()
                .bucket(&cf.bucket_name)
                .key(key)
                .send()
                .await
                .map_err(|e| sdk_error("s3 delete_object", &e))?;
            sink.log(&format!("削除: s3://{}/{key}", cf.bucket_name));
        }
    }
    sink.success(&format!("{total} 件を削除しました"));
    Ok(())
}

// ---- cloudfront-keys ----

pub async fn keys_destroy(
    cli: &CliEnv,
    target: &EdgeTarget,
    yes: bool,
    sink: &mut dyn Sink,
) -> Result<()> {
    let stage = &target.stage.stage;
    confirm(
        cli,
        &format!(
            "stage '{stage}' の CloudFront signing key リソースを削除しますか？\
             (署名済み URL が無効になります)"
        ),
        yes,
    )?;
    let (context, _) = load_context(cli, stage)?;
    if context.cloudfront.is_empty() {
        bail!("cloudfront is not configured for this stage");
    }
    let name = target.name.as_deref().filter(|n| !n.is_empty());
    let selected: Vec<&CloudFrontContext> = context
        .cloudfront
        .iter()
        .filter(|(_, cf)| cf.signing_key.as_deref().is_some_and(|k| !k.is_empty()))
        .filter(|(n, _)| name.is_none_or(|name| name == n.as_str()))
        .map(|(_, cf)| cf)
        .collect();
    if let (Some(name), true) = (name, selected.is_empty()) {
        bail!("cloudfront_keys '{name}' is not configured");
    }
    let sdk = cli.sdk().await.clone();
    let (stacks, store) = (AwsStacks { sdk: &sdk }, AwsSecretStore::new(sdk.clone()));
    let edge = EdgeDeploy {
        stacks: &stacks,
        store: &store,
        waits: EdgeWaits::default(),
    };
    for cf in selected {
        sink.info(&format!("[{}]", cf.name));
        edge.keys_delete(cf, sink).await?;
    }
    sink.success("cloudfront_keys was deleted successfully.");
    Ok(())
}

// ---- cloudfront-waf ----

/// 消す WAF の stack と、紐付きを調べる CloudFront の stack
#[derive(Debug, PartialEq, Eq)]
struct WafTarget {
    /// cloudfront 名
    name: String,
    /// us-east-1 に在る
    waf_stack: String,
    cloudfront_stack: String,
    cloudfront_region: String,
    /// pocket.toml に `[cloudfront.<name>]` が在るか (無い名前は打ち間違いかもしれない)
    cloudfront_declared: bool,
}

/// destroy の対象。WAF を外す順は「waf 宣言を消して deploy → destroy」なので、
/// `--name` があれば宣言に頼らず stack 名 (`<stage>-<project>-<name>-waf`) から決める。
/// `--name` が無ければ waf 宣言のある cloudfront 全部
fn waf_destroy_targets(context: &Context, name: Option<&str>) -> Result<Vec<WafTarget>> {
    let Some(name) = name.filter(|n| !n.is_empty()) else {
        return Ok(context
            .cloudfront
            .iter()
            .filter(|(_, cf)| cf.waf.is_some())
            .map(|(_, cf)| WafTarget {
                name: cf.name.clone(),
                waf_stack: cf_stack::waf_stack_name(cf),
                cloudfront_stack: cf_stack::cloudfront_stack_name(cf),
                cloudfront_region: cf.region.clone(),
                cloudfront_declared: true,
            })
            .collect());
    };
    let general = context
        .general
        .as_ref()
        .context("general context is not configured")?;
    // `CloudFrontContext::slug` と同じ形 (宣言が無いと Context に無いので、ここで組む)
    let slug = format!("{}-{}-{name}", context.stage, context.project_name);
    Ok(vec![WafTarget {
        name: name.to_string(),
        waf_stack: format!("{slug}-waf"),
        cloudfront_stack: format!("{slug}-cloudfront"),
        cloudfront_region: general.region.clone(),
        cloudfront_declared: context.cloudfront.get(name).is_some(),
    }])
}

/// WebACL が CloudFront に紐付いたままなら止める (紐付いたままの WebACL は消せない)。
/// CloudFront の stack の deploy 済み template が、WAF stack の output の ARN を
/// `WebACLId` に持つかで見る
async fn ensure_waf_detached(
    stacks: &impl Stacks,
    target: &WafTarget,
    waf: Option<&StackDescription>,
    stage: &str,
) -> Result<()> {
    // output の無い stack は作成が完了していない (CloudFront の template に入る ARN は
    // 完成した stack の output からしか来ない) ので、紐付きは無い
    let Some(arn) = stack_outputs(waf)
        .and_then(|outputs| outputs.get("WebACLArn").cloned())
        .filter(|arn| !arn.is_empty())
    else {
        return Ok(());
    };
    let (region, stack) = (&target.cloudfront_region, &target.cloudfront_stack);
    let name = &target.name;
    let cloudfront = stacks.describe(region, stack).await?;
    match cfn_status(cloudfront.as_ref())? {
        ResourceStatus::NoExist => return Ok(()),
        // 更新の途中は、template と実際の紐付きが一致しない
        ResourceStatus::Progress => bail!(
            "CloudFront '{name}' の stack ({stack}) が更新中です。\
             完了を待ってから再実行してください"
        ),
        _ => {}
    }
    let template = stacks.template(region, stack).await?;
    if template.is_some_and(|body| body.contains(&arn)) {
        bail!(
            "WebACL が CloudFront '{name}' に紐付いたままです。先に pocket.toml の \
             [cloudfront.{name}.waf] を消して `pocket deploy --stage {stage}` し、\
             その後でこのコマンドを再実行してください"
        );
    }
    Ok(())
}

/// 全対象を調べてから消す (1 件でも止める条件に当たれば、どの対象も消さない)
async fn waf_destroy_run<K: Stacks, S: SecretStore>(
    edge: &EdgeDeploy<'_, K, S>,
    targets: &[WafTarget],
    prompt: &dyn Prompt,
    stage: &str,
    sink: &mut dyn Sink,
) -> Result<()> {
    if targets.is_empty() {
        sink.info(
            "waf 宣言のある cloudfront はありません。宣言を消した後に残った WAF stack は \
             --name <cloudfront 名> で指定してください",
        );
        return Ok(());
    }
    let mut existing = Vec::new();
    for target in targets {
        let waf = edge.stacks.describe(EDGE_REGION, &target.waf_stack).await?;
        if cfn_status(waf.as_ref())? == ResourceStatus::NoExist {
            if !target.cloudfront_declared {
                sink.warning(&format!(
                    "cloudfront '{}' は pocket.toml に宣言されていません \
                     (stack 名 {} で探しました)",
                    target.name, target.waf_stack
                ));
            }
            sink.info(&format!(
                "WAF stack '{}' ({EDGE_REGION}) はありません (already deleted)",
                target.waf_stack
            ));
            continue;
        }
        ensure_waf_detached(edge.stacks, target, waf.as_ref(), stage).await?;
        existing.push(target);
    }
    if existing.is_empty() {
        return Ok(());
    }
    let question = format!("stage '{stage}' の WAF WebACL を削除しますか？(IP 制限が解除されます)");
    if !prompt.confirm(&question, false)? {
        bail!("Aborted!");
    }
    for target in existing {
        sink.info(&format!("[{}]", target.name));
        edge.waf_delete(&target.waf_stack, sink).await?;
    }
    sink.success("cloudfront_waf was deleted successfully.");
    Ok(())
}

pub async fn waf_destroy(
    cli: &CliEnv,
    target: &EdgeTarget,
    yes: bool,
    sink: &mut dyn Sink,
) -> Result<()> {
    let stage = &target.stage.stage;
    // 確認の前に読むので、読み込みで AWS を書き換えない (削除予定の managed secret を
    // 復元しない)。対象を決めるのに使うのは stage・project 名・cloudfront の宣言だけ
    let (context, _) = load_context_read_only(cli, stage)?;
    let targets = waf_destroy_targets(&context, target.name.as_deref())?;
    let sdk = cli.sdk().await.clone();
    let (stacks, store) = (AwsStacks { sdk: &sdk }, AwsSecretStore::new(sdk.clone()));
    let edge = EdgeDeploy {
        stacks: &stacks,
        store: &store,
        waits: EdgeWaits::default(),
    };
    let prompt = Interaction::new(cli, yes);
    waf_destroy_run(&edge, &targets, &prompt, stage, sink).await
}

// ---- inbound ----

pub async fn inbound_destroy(
    cli: &CliEnv,
    stage: &str,
    name: &str,
    yes: bool,
    sink: &mut dyn Sink,
) -> Result<()> {
    let (context, _) = load_context(cli, stage)?;
    let Some(inlet) = context.inbound.get(name) else {
        bail!("inbound.{name} がありません");
    };
    confirm(
        cli,
        "受信停止後36時間以上経過し、原本の照合・必要な退避を終えましたか？",
        yes,
    )?;
    let sdk = cli.sdk().await.clone();
    let (stacks, aws) = (AwsStacks { sdk: &sdk }, AwsInbound { sdk: &sdk });
    inbound_deploy(&stacks, &aws).delete(inlet).await?;
    let domain = &inlet.config.domain;
    for (other_name, other) in context.inbound.iter() {
        if other_name == name || &other.config.domain != domain {
            continue;
        }
        let description = stacks.describe(&other.region, &other.resource_name).await?;
        if cfn_status(description.as_ref())? != ResourceStatus::NoExist {
            sink.print(&format!(
                "inbound.{other_name} が {domain} を使用中のため、domainは残します"
            ));
            return Ok(());
        }
    }
    let Some(domain_context) = context.inbound_domain.get(domain) else {
        bail!("inbound domain {domain} がありません");
    };
    let aws = AwsInboundDomain { sdk: &sdk };
    inbound_domain_deploy(&stacks, &aws)
        .delete(domain_context)
        .await
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::deploy::interaction::testing::FakePrompt;
    use crate::deploy::stacks::fake::FakeStacks;
    use crate::deploy::testing::FakeStore;
    use crate::stack::ops::WaitOptions;
    use crate::stack::testing::vector_context;
    use crate::status::sink::Recorded;

    /// web / admin の両方に waf 宣言がある (stage = dev、project = cf)
    const VECTOR: &str = "toml_vectors/cloudfront_full.dev";
    const ARN: &str = "arn:aws:wafv2:us-east-1:123456789012:global/webacl/dev-cf-web/abc";

    fn run<T>(future: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("runtime")
            .block_on(future)
    }

    fn edge<'a>(
        stacks: &'a FakeStacks,
        store: &'a FakeStore,
    ) -> EdgeDeploy<'a, FakeStacks, FakeStore> {
        let wait = WaitOptions {
            attempts: 3,
            interval: Duration::ZERO,
            timeout_secs: 0,
        };
        EdgeDeploy {
            stacks,
            store,
            waits: EdgeWaits {
                acm: wait,
                waf: wait,
                keys: wait,
                delete: wait,
            },
        }
    }

    /// waf 宣言に頼らずに組んだ対象 (`--name` を渡したときの形)
    fn named(name: &str) -> WafTarget {
        let targets = waf_destroy_targets(&vector_context(VECTOR), Some(name)).expect("targets");
        targets.into_iter().next().expect("1 件")
    }

    /// WAF stack (output に ARN) と CloudFront の stack を置く
    fn deployed(stacks: &FakeStacks, target: &WafTarget, cloudfront_status: &str, body: &str) {
        stacks.put(
            &target.waf_stack,
            FakeStacks::description("CREATE_COMPLETE", "x", &[("WebACLArn", ARN)]),
        );
        stacks.put(
            &target.cloudfront_stack,
            FakeStacks::description(cloudfront_status, "x", &[]),
        );
        stacks
            .templates
            .borrow_mut()
            .insert(target.cloudfront_stack.clone(), body.to_string());
    }

    fn destroy(
        stacks: &FakeStacks,
        targets: &[WafTarget],
        prompt: &FakePrompt,
    ) -> (Result<()>, String) {
        let store = FakeStore::default();
        let mut sink = Recorded::default();
        let result = run(waf_destroy_run(
            &edge(stacks, &store),
            targets,
            prompt,
            "dev",
            &mut sink,
        ));
        let output: Vec<&str> = sink.0.iter().map(|record| record.2.as_str()).collect();
        (result, output.join("\n"))
    }

    #[test]
    fn test_waf_destroy_targets_resolve_without_declaration() {
        let mut context = vector_context(VECTOR);
        // 宣言があるとき: `--name` から組んだ名前が、宣言から作る名前と一致する
        let cf = context.cloudfront.get("web").expect("web").clone();
        let declared = WafTarget {
            name: "web".to_string(),
            waf_stack: cf_stack::waf_stack_name(&cf),
            cloudfront_stack: cf_stack::cloudfront_stack_name(&cf),
            cloudfront_region: cf.region.clone(),
            cloudfront_declared: true,
        };
        assert_eq!(declared.waf_stack, "dev-cf-web-waf");
        assert_eq!(
            waf_destroy_targets(&context, Some("web")).expect("web"),
            [declared]
        );
        // `--name` なしは waf 宣言のあるものだけ
        let names = |context: &Context| -> Vec<String> {
            let targets = waf_destroy_targets(context, None).expect("all");
            targets.into_iter().map(|target| target.name).collect()
        };
        assert_eq!(names(&context), ["web", "admin"]);
        // waf 宣言を消した後 (cloudfront 宣言は残る)
        for (_, cf) in context.cloudfront.0.iter_mut() {
            cf.waf = None;
        }
        assert!(names(&context).is_empty());
        let web = waf_destroy_targets(&context, Some("web")).expect("web");
        assert_eq!(web[0].waf_stack, "dev-cf-web-waf");
        assert_eq!(web[0].cloudfront_stack, "dev-cf-web-cloudfront");
        assert!(web[0].cloudfront_declared);
        // cloudfront 宣言ごと消した後 (空文字の `--name` は無し扱い)
        context.cloudfront.0.clear();
        let gone = waf_destroy_targets(&context, Some("web")).expect("gone");
        assert_eq!(gone[0].waf_stack, "dev-cf-web-waf");
        assert_eq!(gone[0].cloudfront_region, cf.region);
        assert!(!gone[0].cloudfront_declared);
        assert!(waf_destroy_targets(&context, Some(""))
            .expect("empty")
            .is_empty());
    }

    #[test]
    fn test_waf_destroy_deletes_detached_stack() {
        let (stacks, target) = (FakeStacks::default(), named("web"));
        // waf 宣言を消して deploy した後の template (WebACLId の行が無い)
        deployed(
            &stacks,
            &target,
            "UPDATE_COMPLETE",
            "DistributionConfig: {}",
        );
        let prompt = FakePrompt::answering(true);
        let (result, output) = destroy(&stacks, &[target], &prompt);
        result.expect("destroy");
        assert_eq!(stacks.writes(), ["delete us-east-1 dev-cf-web-waf"]);
        assert_eq!(prompt.asked.borrow().len(), 1, "事前チェックの後に確認する");
        assert!(output.contains("deleted successfully"), "{output}");
        // CloudFront の stack が無い・WAF stack に output が無い (作成が未完了) ときも消す
        let (stacks, target) = (FakeStacks::default(), named("web"));
        stacks.put(
            &target.waf_stack,
            FakeStacks::description("ROLLBACK_COMPLETE", "x", &[]),
        );
        let (result, _) = destroy(&stacks, &[target], &FakePrompt::yes());
        result.expect("destroy");
        assert_eq!(stacks.writes(), ["delete us-east-1 dev-cf-web-waf"]);
    }

    #[test]
    fn test_waf_destroy_aborts_when_declined() {
        let (stacks, target) = (FakeStacks::default(), named("web"));
        deployed(
            &stacks,
            &target,
            "UPDATE_COMPLETE",
            "DistributionConfig: {}",
        );
        let (result, _) = destroy(&stacks, &[target], &FakePrompt::answering(false));
        assert_eq!(result.expect_err("中止").to_string(), "Aborted!");
        assert!(stacks.writes().is_empty());
    }

    #[test]
    fn test_waf_destroy_stops_while_attached() {
        let attached = format!("DistributionConfig:\n  WebACLId: \"{ARN}\"\n");
        let (stacks, target) = (FakeStacks::default(), named("web"));
        deployed(&stacks, &target, "UPDATE_COMPLETE", &attached);
        let prompt = FakePrompt::answering(true);
        let (result, _) = destroy(&stacks, &[target], &prompt);
        let error = result.expect_err("紐付き中").to_string();
        assert!(error.contains("[cloudfront.web.waf]"), "{error}");
        assert!(error.contains("pocket deploy --stage dev"), "{error}");
        assert!(stacks.writes().is_empty());
        assert!(prompt.asked.borrow().is_empty(), "止めるときは聞かない");
        // 2 件のうち後ろの 1 件だけが紐付き中でも、どれも消さない
        let (stacks, web, admin) = (FakeStacks::default(), named("web"), named("admin"));
        deployed(&stacks, &admin, "UPDATE_COMPLETE", "DistributionConfig: {}");
        deployed(&stacks, &web, "UPDATE_COMPLETE", &attached);
        let (result, _) = destroy(&stacks, &[admin, web], &FakePrompt::yes());
        let error = result.expect_err("紐付き中").to_string();
        assert!(error.contains("CloudFront 'web'"), "{error}");
        assert!(stacks.writes().is_empty());
    }

    #[test]
    fn test_waf_destroy_stops_while_cloudfront_is_updating() {
        let (stacks, target) = (FakeStacks::default(), named("web"));
        // 宣言を消した deploy の途中 (template は新しいが、紐付きは外れていないかもしれない)
        deployed(
            &stacks,
            &target,
            "UPDATE_IN_PROGRESS",
            "DistributionConfig: {}",
        );
        let (result, _) = destroy(&stacks, &[target], &FakePrompt::yes());
        let error = result.expect_err("更新中").to_string();
        assert!(error.contains("更新中"), "{error}");
        assert!(stacks.writes().is_empty());
    }

    #[test]
    fn test_waf_destroy_succeeds_when_stack_is_missing() {
        let stacks = FakeStacks::default();
        let prompt = FakePrompt::answering(true);
        let (result, output) = destroy(&stacks, &[named("web")], &prompt);
        result.expect("already deleted");
        assert!(
            output
                .contains("WAF stack 'dev-cf-web-waf' (us-east-1) はありません (already deleted)"),
            "{output}"
        );
        assert!(!output.contains("宣言されていません"), "{output}");
        assert_eq!(stacks.calls(), ["describe us-east-1 dev-cf-web-waf"]);
        assert!(prompt.asked.borrow().is_empty());
        // 宣言に無い名前は、探した stack 名を出す (打ち間違いに気づけるように)
        let (result, output) = destroy(&stacks, &[named("wbe")], &prompt);
        result.expect("already deleted");
        assert!(
            output.contains("cloudfront 'wbe' は pocket.toml に宣言されていません"),
            "{output}"
        );
        assert!(output.contains("dev-cf-wbe-waf"), "{output}");
        assert!(stacks.writes().is_empty());
    }

    #[test]
    fn test_waf_destroy_without_targets_is_noop() {
        let stacks = FakeStacks::default();
        let (result, output) = destroy(&stacks, &[], &FakePrompt::yes());
        result.expect("0 件");
        assert!(output.contains("--name"), "{output}");
        assert!(stacks.calls().is_empty());
    }

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn test_reloaded_env_overlays_fresh_values() {
        let current = map(&[("A", "1"), ("B", "old"), ("KEEP", "x")]);
        let fresh = map(&[("A", "1"), ("B", "new"), ("C", "3")]);
        let (env, changed) = reloaded_env(&current, &fresh);
        assert_eq!(
            env,
            map(&[("A", "1"), ("B", "new"), ("C", "3"), ("KEEP", "x")])
        );
        assert_eq!(changed, ["B", "C"]);
        let (same, none) = reloaded_env(&env, &fresh);
        assert_eq!(same, env);
        assert!(none.is_empty());
    }

    #[test]
    fn test_stale_keys_are_sorted_and_exclude_local() {
        let local: BTreeMap<String, std::path::PathBuf> = [
            ("static/a.js".to_string(), "a.js".into()),
            ("static/b.js".to_string(), "b.js".into()),
        ]
        .into_iter()
        .collect();
        let existing = vec![
            "static/z.old".to_string(),
            "static/a.js".to_string(),
            "static/c.old".to_string(),
        ];
        assert_eq!(
            stale_keys(&existing, &local),
            ["static/c.old", "static/z.old"]
        );
    }
}
