//! origin verify の既定化に伴う、既存の stage の一度きりの切り替え。
//!
//! **利用者の移行が済んだ後の版で、この module・[`super::pipeline::Phase::OriginVerifyMigration`]・
//! `pocket migrate-origin-verify` を消す** (deploy のコアはこの切り替えを知らない)。
//!
//! lambda route に載せた handler の API は、CloudFront が付ける secret header を Lambda
//! authorizer で検証する。deploy は container → cloudfront の順に stack を書くので、
//! 「secret header をまだ付けていない deploy 済みの cloudfront」があるまま container に
//! 認可を付けると、cloudfront の更新が終わるまで CloudFront 経由の request が拒否される。
//!
//! - [`check`]: container の stack を書く前に呼ぶ。そういう cloudfront があれば、何も
//!   書かずに止めて移行コマンドを案内する
//! - [`run`] (`pocket migrate-origin-verify`): secret が無ければ作り、該当する cloudfront の
//!   stack だけを先に更新する (container には触れない)。続く `pocket deploy` が container に
//!   認可を付ける

use anyhow::{bail, Result};
use magic_pocket_settings::context::Context;

use super::cloudfront::{CloudFrontAws, CloudFrontDeploy};
use super::mediator::{ErrorLevel, Mediator};
use super::parts;
use super::secret_store::SecretStore;
use super::stacks::{AwsStacks, Stacks};
use crate::aws_util::Sdk;
use crate::cli_env::CliEnv;
use crate::context::load_context;
use crate::stack::cloudfront::cloudfront_stack_name;
use crate::stack::ops::{cfn_status, ResourceStatus};
use crate::status::sink::Sink;

/// lambda route の origin (API Gateway) だけが持つ、cloudfront の template の記述
const LAMBDA_ORIGIN_MARK: &str = "CustomOriginConfig";
/// CloudFront が origin に付ける secret header の名前
const ORIGIN_VERIFY_HEADER: &str = "X-Pocket-Origin-Verify";

/// 移行が要る cloudfront の名前 (設定の順)。
///
/// lambda route を持つ cloudfront のうち、deploy 済みの stack の template が lambda route の
/// origin を持ち、secret header を付けていないもの。handler の `allow_direct` は見ない
/// (secret header は lambda route があれば必ず付ける)。stack が無い cloudfront は、最初から
/// secret header つきで作るので対象外
pub async fn pending(stacks: &impl Stacks, ctx: &Context) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for cf in ctx.cloudfront.values().filter(|cf| cf.enable_origin_verify) {
        let stack_name = cloudfront_stack_name(cf);
        let description = stacks.describe(&cf.region, &stack_name).await?;
        match cfn_status(description.as_ref())? {
            ResourceStatus::NoExist => continue,
            ResourceStatus::Progress => bail!(
                "cloudfront '{}' の stack ({stack_name}) が更新中です。\
                 完了を待ってから再実行してください。",
                cf.name
            ),
            _ => {}
        }
        let Some(template) = stacks.template(&cf.region, &stack_name).await? else {
            continue;
        };
        if template.contains(LAMBDA_ORIGIN_MARK) && !template.contains(ORIGIN_VERIFY_HEADER) {
            names.push(cf.name.clone());
        }
    }
    Ok(names)
}

/// 移行が要る cloudfront があれば、何も書かずに止める (container の stack を書く前に呼ぶ)
pub async fn check(sdk: &Sdk, ctx: &Context, stage: &str) -> Result<()> {
    check_with(&AwsStacks { sdk }, ctx, stage).await
}

async fn check_with(stacks: &impl Stacks, ctx: &Context, stage: &str) -> Result<()> {
    let names = pending(stacks, ctx).await?;
    if names.is_empty() {
        return Ok(());
    }
    bail!(
        "この版から、CloudFront の lambda route に載せた handler は CloudFront 経由の \
         request だけを受けます。次の cloudfront は、origin に secret header をまだ付けて\
         いません: {}\n\
         先に `pocket migrate-origin-verify --stage {stage}` を実行してください \
         (CloudFront に secret header を付けます。pocket.toml を変える前に実行します)。\n\
         execute-api の URL を直接使っている handler には \
         `apigateway = {{ allow_direct = true }}` を付けてください。",
        names.join(", ")
    )
}

/// `pocket migrate-origin-verify --stage <stage>`
pub async fn run(cli: &CliEnv, stage: &str, sink: &mut dyn Sink) -> Result<()> {
    let sdk = cli.sdk().await.clone();
    crate::image_build::check_aws_credentials(&sdk).await?;
    let (ctx, _) = load_context(cli, stage)?;
    let (stacks, aws, store) = parts::cloudfront_env(&sdk);
    let deploy = parts::cloudfront_deploy(&stacks, &aws, &store);
    migrate(&deploy, &ctx, stage, sink, || {
        Ok(load_context(cli, stage)?.0)
    })
    .await
}

/// 移行の手順。`reload` は secret の用意の後に Context を作り直す
async fn migrate<K: Stacks, A: CloudFrontAws, S: SecretStore>(
    deploy: &CloudFrontDeploy<'_, K, A, S>,
    ctx: &Context,
    stage: &str,
    sink: &mut dyn Sink,
    reload: impl FnOnce() -> Result<Context>,
) -> Result<()> {
    let names = pending(deploy.stacks, ctx).await?;
    if names.is_empty() {
        sink.print("移行は不要です (secret header を付けていない cloudfront はありません)。");
        return Ok(());
    }
    // 既にある secret は作り直さない・消さない
    Mediator {
        ctx,
        store: deploy.store,
    }
    .create_pocket_managed_secrets(sink, ErrorLevel::Ignore)
    .await?;
    let ctx = reload()?;
    for name in &names {
        sink.log(&format!(
            "cloudfront '{name}' の origin に secret header を付けます ..."
        ));
        deploy.update(&ctx, name, sink).await?;
    }
    let remaining = pending(deploy.stacks, &ctx).await?;
    if !remaining.is_empty() {
        bail!(
            "cloudfront の更新の後も、origin に secret header が付いていません: {}",
            remaining.join(", ")
        );
    }
    sink.success(&format!(
        "cloudfront に secret header を付けました: {}",
        names.join(", ")
    ));
    sink.print(&format!(
        "続けて `pocket deploy --stage {stage}` を実行してください \
         (handler の API に認可を付けます)。"
    ));
    Ok(())
}

#[cfg(test)]
mod tests;
