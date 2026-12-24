//! container の deploy の手順 (Python 版 `resources/container.py` の
//! deploy_init / create / update)。
//!
//! image の切り替えは stack の更新に含める: template の `ImageUri` が ECR の `:<stage>` tag の
//! image の digest を持ち、image・環境変数・role の権限が CloudFormation の 1 回の更新で入る
//! (role → 環境変数 → image の順。更新が失敗すれば、image も前の digest へ戻る)。
//!
//! AWS の呼び出しは [`ContainerAws`] / [`LambdaApi`] / [`SecretStore`] の裏に置き、手順の
//! 順序と分岐を fake でテストする。

use anyhow::{bail, Context as _, Result};
use magic_pocket_settings::context::{ContainerContext, Context};
use serde_json::Value as Json;

use super::lambda::{self, LambdaApi, WaitUpdate};
use super::mediator::{Mediator, SecretsReady};
use super::secret_store::SecretStore;
use super::template_secrets;
use crate::stack::ops::{
    cfn_status, ensure_applied, template_synced, wait_status, ResourceStatus, StackApi,
    StackDescription, StackResource, WaitOptions,
};
use crate::stack::{vpc as vpc_stack, StackTemplate};
use crate::status::sink::Sink;

/// 外部 VPC の stack が共有を許可していることを示すタグ
const SHARABLE_TAG: &str = "pocket:sharable";

/// container の deploy が使う AWS の操作 (Lambda と secret store を除く)
pub trait ContainerAws {
    async fn describe_stack(&self, region: &str, name: &str) -> Result<Option<StackDescription>>;
    async fn stack_resources(&self, region: &str, name: &str) -> Result<Vec<StackResource>>;
    /// deploy 済みの template のテキスト。stack が無ければ `None`
    async fn uploaded_template(&self, region: &str, name: &str) -> Result<Option<String>>;
    async fn create_stack(&self, stack: &StackTemplate) -> Result<()>;
    async fn update_stack(&self, stack: &StackTemplate) -> Result<()>;
    /// 外部 VPC の stack に、この project が使っていることを示すタグを付ける
    async fn add_consumer_tag(&self, region: &str, stack_arn: &str, slug: &str) -> Result<()>;
    /// container の stack の template を描く (RDS / DSQL / VPC の実体と、ECR の `:<stage>`
    /// tag の image の digest を引く)。digest は template の `ImageUri` に入れた値
    /// (`sha256:` を除いた hex = Lambda の `CodeSha256`)。image が ECR に無ければ `None`
    async fn container_template(
        &self,
        ctx: &Context,
        c: &ContainerContext,
        sink: &mut dyn Sink,
    ) -> Result<(StackTemplate, Option<String>)>;
    /// ECR repository の URI。無ければ `None`
    async fn repository_uri(&self, c: &ContainerContext) -> Result<Option<String>>;
    /// image の用意 (昇格なら tag の付け替え、そうでなければ build & push)
    async fn sync_image(&self, c: &ContainerContext) -> Result<()>;
}

/// 待機の間隔と回数
#[derive(Debug, Clone, Copy)]
pub struct Waits {
    /// managed VPC の stack の完了待ち
    pub vpc: WaitOptions,
    /// container の stack の作成・更新の完了待ち (Python 版は 600 秒を 10 秒おき)
    pub stack: WaitOptions,
    pub lambda: WaitUpdate,
}

impl Default for Waits {
    fn default() -> Self {
        Self {
            vpc: WaitOptions::default(),
            stack: WaitOptions::new(600, 10),
            lambda: WaitUpdate::default(),
        }
    }
}

pub struct ContainerDeploy<'a, A, L, S> {
    pub aws: &'a A,
    pub lambda: &'a L,
    pub store: &'a S,
    pub waits: Waits,
}

/// region を固定した stack の読み取り (`wait_status` に渡す)
struct RegionStacks<'a, A> {
    aws: &'a A,
    region: &'a str,
}

impl<A: ContainerAws> StackApi for RegionStacks<'_, A> {
    async fn describe(&self, name: &str) -> Result<Option<StackDescription>> {
        self.aws.describe_stack(self.region, name).await
    }

    async fn resources(&self, name: &str) -> Result<Vec<StackResource>> {
        self.aws.stack_resources(self.region, name).await
    }
}

impl<A: ContainerAws, L: LambdaApi, S: SecretStore> ContainerDeploy<'_, A, L, S> {
    /// stack を作る・更新する前の用意: image と、外部 VPC の検査
    pub async fn deploy_init(&self, c: &ContainerContext) -> Result<()> {
        self.aws.sync_image(c).await?;
        let Some(vpc) = c.vpc.as_ref().filter(|vpc| !vpc.manage) else {
            return Ok(());
        };
        let name = vpc_stack::stack_name(vpc);
        let description = self.aws.describe_stack(&vpc.region, &name).await?;
        let Some(description) = description
            .as_ref()
            .filter(|d| cfn_status(Some(d)).is_ok_and(|s| s != ResourceStatus::NoExist))
        else {
            bail!("外部 VPC スタック '{name}' が見つかりません。");
        };
        let sharable = description
            .tags
            .iter()
            .any(|(key, value)| key == SHARABLE_TAG && value == "true");
        if !sharable {
            bail!("VPC '{name}' は共有が許可されていません (sharable = true が必要です)");
        }
        self.aws
            .add_consumer_tag(&vpc.region, &description.stack_id, &c.slug)
            .await
    }

    /// stack が無い container を作る。`reload` は secret の用意の後に Context を作り直す
    pub async fn create(
        &self,
        ctx: &Context,
        container: &str,
        sink: &mut dyn Sink,
        reload: impl FnOnce() -> Result<Context>,
    ) -> Result<()> {
        let c = find(ctx, container)?;
        if let Some(vpc) = c.vpc.as_ref().filter(|vpc| vpc.manage) {
            let stacks = RegionStacks {
                aws: self.aws,
                region: &vpc.region,
            };
            wait_status(
                &stacks,
                &vpc_stack::stack_name(vpc),
                "vpc",
                ResourceStatus::Completed,
                self.waits.vpc,
            )
            .await?;
        }
        sink.print("Creating secrets ...");
        let SecretsReady(ctx) = self
            .mediator(ctx)
            .ensure_pocket_managed_secrets(sink, reload)
            .await?;
        let c = find(&ctx, container)?;
        self.require_origin_verify_secret(&ctx, c).await?;
        sink.print("Creating cloudformation stack for container ...");
        let (stack, _) = self.template_with_image(&ctx, c, sink).await?;
        self.show_acm_manual_request(c, &stack, sink).await?;
        self.aws.create_stack(&stack).await?;
        self.wait_stack(&stack).await
    }

    /// 既にある container を更新する: (template が変わっていれば) stack の更新 → image の
    /// 照合と修復 → DEPLOY_HASH の同期。
    ///
    /// image は stack の更新で切り替わる (template の `ImageUri` が digest を持つ)。照合は、
    /// stack の外で image が差し替えられた function を、ECR の今の image へ戻すためのもの
    pub async fn update(
        &self,
        ctx: &Context,
        container: &str,
        sink: &mut dyn Sink,
        reload: impl FnOnce() -> Result<Context>,
    ) -> Result<()> {
        let SecretsReady(ctx) = self
            .mediator(ctx)
            .ensure_pocket_managed_secrets(sink, reload)
            .await?;
        let c = find(&ctx, container)?;
        self.require_origin_verify_secret(&ctx, c).await?;
        let (stack, image_hash) = self.template_with_image(&ctx, c, sink).await?;
        self.show_acm_manual_request(c, &stack, sink).await?;
        let description = self.aws.describe_stack(&stack.region, &stack.name).await?;
        if !template_synced(description.as_ref(), &stack)? {
            self.aws.update_stack(&stack).await?;
            self.wait_stack(&stack).await?;
            // 待ちが見逃した rollback の後に、戻った image を差し替えない
            let updated = self.aws.describe_stack(&stack.region, &stack.name).await?;
            ensure_applied(updated.as_ref(), &stack)?;
        }
        self.repair_images(c, &image_hash, sink).await?;
        lambda::sync_deploy_hash(self.lambda, sink, c, self.waits.lambda).await
    }

    /// template と、その `ImageUri` に入れた image の digest。image が ECR に無ければ止める
    /// (tag の `ImageUri` の template を deploy しない)
    async fn template_with_image(
        &self,
        ctx: &Context,
        c: &ContainerContext,
        sink: &mut dyn Sink,
    ) -> Result<(StackTemplate, String)> {
        let (stack, image_hash) = self.aws.container_template(ctx, c, sink).await?;
        let image_hash = image_hash.with_context(|| {
            format!(
                "image :{} が ECR repository '{}' に見つかりません。\
                 container '{}' の stack を deploy できません。",
                c.stage, c.ecr_name, c.name
            )
        })?;
        Ok((stack, image_hash))
    }

    /// ECR の今の image で動いていない function の image を差し替える
    async fn repair_images(
        &self,
        c: &ContainerContext,
        image_hash: &str,
        sink: &mut dyn Sink,
    ) -> Result<()> {
        let mut repaired = Vec::new();
        let mut image_uri = None;
        for (key, handler) in c.handlers.iter() {
            let name = &handler.function_name;
            let state = self.lambda.state(name).await?;
            if state.last_update_status.is_none() {
                sink.print(&format!("function {key} was not found and skipped."));
                continue;
            }
            if state.code_sha256.as_deref() == Some(image_hash) {
                continue;
            }
            if image_uri.is_none() {
                let uri =
                    self.aws.repository_uri(c).await?.with_context(|| {
                        format!("ECR repository '{}' が存在しません。", c.ecr_name)
                    })?;
                image_uri = Some(format!("{uri}@sha256:{image_hash}"));
            }
            let uri = image_uri.as_deref().unwrap_or_default();
            lambda::update_code(self.lambda, sink, name, uri).await?;
            repaired.push(name);
        }
        for name in repaired {
            lambda::wait_update(self.lambda, name, self.waits.lambda).await?;
        }
        Ok(())
    }

    /// authorizer を付ける handler があるのに origin verify の secret が store に無ければ
    /// 止める (どの request も通さない authorizer を deploy しない)
    async fn require_origin_verify_secret(
        &self,
        ctx: &Context,
        c: &ContainerContext,
    ) -> Result<()> {
        if !c.use_origin_verify {
            return Ok(());
        }
        let secrets = match template_secrets::container_origin_verify_view(ctx, c) {
            Some(view) => self.store.read(view).await?,
            None => Default::default(),
        };
        if template_secrets::origin_verify_sha256(&secrets).is_none() {
            bail!(
                "origin verify の secret '{}' が managed secrets に見つかりません。\
                 container '{}' の API に認可を付けられないので、deploy を止めます。",
                template_secrets::ORIGIN_VERIFY_SECRET_KEY,
                c.name
            );
        }
        Ok(())
    }

    fn mediator<'m>(&'m self, ctx: &'m Context) -> Mediator<'m, S> {
        Mediator {
            ctx,
            store: self.store,
        }
    }

    async fn wait_stack(&self, stack: &StackTemplate) -> Result<()> {
        let stacks = RegionStacks {
            aws: self.aws,
            region: &stack.region,
        };
        wait_status(
            &stacks,
            &stack.name,
            "container",
            ResourceStatus::Completed,
            self.waits.stack,
        )
        .await
    }

    /// 証明書を手動で検証する構成 (独自ドメインで DNS record を pocket が作らない) で、
    /// 今回の stack 操作が証明書を作る・作り直すなら、手動対応が要ることを知らせる
    async fn show_acm_manual_request(
        &self,
        c: &ContainerContext,
        stack: &StackTemplate,
        sink: &mut dyn Sink,
    ) -> Result<()> {
        let refs = manual_cert_ref_names(c);
        if refs.is_empty() {
            return Ok(());
        }
        let uploaded = self
            .aws
            .uploaded_template(&stack.region, &stack.name)
            .await?;
        if acm_manual_update_required(&refs, uploaded.as_deref(), &stack.body)? {
            sink.warning("You need to request ACM manually to complete stack events.");
            sink.warning("See CloudFormation stack log.");
            sink.warning("Probably, you need to request dns A record to WsgiRegionalDomainName");
        }
        Ok(())
    }
}

fn find<'c>(ctx: &'c Context, container: &str) -> Result<&'c ContainerContext> {
    ctx.container
        .get(container)
        .with_context(|| format!("container '{container}' がこの stage に設定されていません。"))
}

/// DNS record を pocket が作らない独自ドメインの handler の、証明書リソースの名前
fn manual_cert_ref_names(c: &ContainerContext) -> Vec<&str> {
    c.handlers
        .values()
        .filter(|handler| {
            handler
                .apigateway
                .as_ref()
                .is_some_and(|api| api.domain.is_some() && !api.create_records)
        })
        .map(|handler| handler.cloudformation_cert_ref_name.as_str())
        .collect()
}

/// 今回の stack 操作で、手動検証の証明書が作られる・作り直されるか。
///
/// - deploy 済みの template が無い (これから作る)
/// - 証明書リソースが deploy 済みの template に無い
/// - 証明書リソースの定義が変わった
fn acm_manual_update_required(
    cert_ref_names: &[&str],
    uploaded: Option<&str>,
    template: &str,
) -> Result<bool> {
    if cert_ref_names.is_empty() {
        return Ok(false);
    }
    let Some(old) = uploaded.filter(|text| !text.trim().is_empty()) else {
        return Ok(true);
    };
    let old = parse_yaml(old).context("deploy 済みの template を読めません")?;
    let new = parse_yaml(template).context("template を読めません")?;
    if old.is_null() {
        return Ok(true);
    }
    Ok(cert_ref_names.iter().any(|name| {
        let before = &old["Resources"][*name];
        let after = &new["Resources"][*name];
        !after.is_null() && before != after
    }))
}

fn parse_yaml(text: &str) -> Result<Json> {
    Ok(serde_yaml_ng::from_str(text)?)
}

/// AWS に対する [`ContainerAws`]
pub struct AwsContainer<'a> {
    pub build: super::ecr::BuildEnv<'a>,
}

impl AwsContainer<'_> {
    fn cfn(&self, region: &str) -> crate::stack::ops::CfnClient {
        crate::stack::ops::CfnClient::new(self.build.sdk, region)
    }
}

impl ContainerAws for AwsContainer<'_> {
    async fn describe_stack(&self, region: &str, name: &str) -> Result<Option<StackDescription>> {
        self.cfn(region).describe(name).await
    }

    async fn stack_resources(&self, region: &str, name: &str) -> Result<Vec<StackResource>> {
        self.cfn(region).resources(name).await
    }

    async fn uploaded_template(&self, region: &str, name: &str) -> Result<Option<String>> {
        self.cfn(region).template(name).await
    }

    async fn create_stack(&self, stack: &StackTemplate) -> Result<()> {
        self.cfn(&stack.region).create(stack).await
    }

    async fn update_stack(&self, stack: &StackTemplate) -> Result<()> {
        self.cfn(&stack.region).update(stack).await
    }

    async fn add_consumer_tag(&self, region: &str, stack_arn: &str, slug: &str) -> Result<()> {
        if stack_arn.is_empty() {
            return Ok(());
        }
        self.build
            .sdk
            .client::<aws_sdk_resourcegroupstagging::Client>(region)
            .tag_resources()
            .resource_arn_list(stack_arn)
            .tags(format!("pocket:consumer:{slug}"), "deployed")
            .send()
            .await
            .map_err(|e| crate::aws_util::sdk_error("tagging tag_resources", &e))?;
        Ok(())
    }

    async fn container_template(
        &self,
        ctx: &Context,
        c: &ContainerContext,
        sink: &mut dyn Sink,
    ) -> Result<(StackTemplate, Option<String>)> {
        // 待機や secret の用意の後に呼ばれるので、毎回 AWS から引き直す
        let mut evaluator = crate::status::aws::AwsEvaluator::new(ctx, self.build.sdk.clone());
        let image_hash = evaluator.image_hash(c).await?;
        let stack = evaluator
            .container_template_for_image(c, image_hash.as_deref(), sink)
            .await?;
        Ok((stack, image_hash))
    }

    async fn repository_uri(&self, c: &ContainerContext) -> Result<Option<String>> {
        let client = self.build.sdk.client::<aws_sdk_ecr::Client>(&c.region);
        super::ecr::repository_uri(&client, &c.ecr_name).await
    }

    async fn sync_image(&self, c: &ContainerContext) -> Result<()> {
        super::ecr::sync_image(&self.build, c).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::cell::RefCell;
    use std::collections::{BTreeMap, BTreeSet};

    use magic_pocket_settings::context::SecretsContext;
    use magic_pocket_settings::model::StoreType;

    use super::super::lambda::{UpdateCodeError, UpdatedFunction};
    use super::super::secret_store::ManagedSecrets;
    use crate::stack::container as container_stack;
    use crate::stack::ops::TEMPLATE_HASH_TAG;
    use crate::stack::testing::context_from_toml;
    use crate::status::container::HandlerState;
    use crate::status::sink::{Stream, Style};

    /// 呼ばれた操作を 1 本の列に記録する fake (手順の順序を確かめる)
    #[derive(Default)]
    struct Fake {
        calls: RefCell<Vec<String>>,
        /// stack 名 → describe の結果
        stacks: RefCell<BTreeMap<String, StackDescription>>,
        uploaded: Option<String>,
        template_body: String,
        repository: Option<String>,
        /// 在る function の名前
        functions: BTreeSet<String>,
        /// function 名 → 動いている image の digest (`CodeSha256`)
        code: RefCell<BTreeMap<String, String>>,
        /// true なら `:<stage>` の image が ECR に無い
        no_image: bool,
        /// true なら、stack の更新が全 function の image を template の digest に切り替える
        stack_updates_code: bool,
        /// true なら、stack の更新が失敗して rollback する
        stack_rolls_back: bool,
        /// true なら、stack の更新が最初の照会より先に rollback を完了する
        stack_rolled_back_at_once: bool,
        /// 次の describe の後に移る stack の状態 (stack 名, 状態)
        next_status: RefCell<Option<(String, String)>>,
        env: RefCell<BTreeMap<String, BTreeMap<String, String>>>,
        /// true なら、書いた managed secret を覚えて読み戻せる (pocket_key → 値)
        keep_secrets: bool,
        secrets: RefCell<BTreeMap<String, ManagedSecrets>>,
    }

    /// ECR の `:<stage>` の image の digest (hex)
    const IMAGE: &str = "newdigest";

    impl Fake {
        fn with_code(self, name: &str, code_sha256: &str) -> Self {
            self.code
                .borrow_mut()
                .insert(name.to_string(), code_sha256.to_string());
            self
        }

        fn call(&self, text: String) {
            self.calls.borrow_mut().push(text);
        }

        fn with_stack(self, name: &str, status: &str, tags: &[(&str, &str)]) -> Self {
            self.stacks.borrow_mut().insert(
                name.to_string(),
                StackDescription {
                    stack_id: format!("arn:stack/{name}"),
                    status: status.to_string(),
                    tags: tags
                        .iter()
                        .map(|(k, v)| (k.to_string(), v.to_string()))
                        .collect(),
                    ..Default::default()
                },
            );
            self
        }

        fn template(&self, c: &ContainerContext) -> StackTemplate {
            StackTemplate {
                name: container_stack::stack_name(c),
                region: c.region.clone(),
                capabilities: Vec::new(),
                tags: Vec::new(),
                export: serde_json::Map::new(),
                body: self.template_body.clone(),
            }
        }
    }

    impl ContainerAws for Fake {
        async fn describe_stack(
            &self,
            _region: &str,
            name: &str,
        ) -> Result<Option<StackDescription>> {
            let description = self.stacks.borrow().get(name).cloned();
            if let Some((stack, status)) = self.next_status.take() {
                let mut stacks = self.stacks.borrow_mut();
                stacks.get_mut(&stack).expect("stack").status = status;
            }
            Ok(description)
        }

        async fn stack_resources(&self, _region: &str, _name: &str) -> Result<Vec<StackResource>> {
            Ok(Vec::new())
        }

        async fn uploaded_template(&self, _region: &str, _name: &str) -> Result<Option<String>> {
            Ok(self.uploaded.clone())
        }

        async fn create_stack(&self, stack: &StackTemplate) -> Result<()> {
            self.call(format!("create_stack {}", stack.name));
            self.stacks.borrow_mut().insert(
                stack.name.clone(),
                StackDescription {
                    status: "CREATE_COMPLETE".to_string(),
                    ..Default::default()
                },
            );
            Ok(())
        }

        async fn update_stack(&self, stack: &StackTemplate) -> Result<()> {
            self.call(format!("update_stack {}", stack.name));
            if self.stack_rolls_back {
                // 実 AWS と同じく、更新中を経て rollback に移る
                let mut stacks = self.stacks.borrow_mut();
                let description = stacks.get_mut(&stack.name).expect("stack");
                description.status = "UPDATE_IN_PROGRESS".to_string();
                let rolled_back = "UPDATE_ROLLBACK_COMPLETE".to_string();
                *self.next_status.borrow_mut() = Some((stack.name.clone(), rolled_back));
                return Ok(());
            }
            if self.stack_rolled_back_at_once {
                // タグは更新の前の値に戻っている
                let mut stacks = self.stacks.borrow_mut();
                let description = stacks.get_mut(&stack.name).expect("stack");
                description.status = "UPDATE_ROLLBACK_COMPLETE".to_string();
                return Ok(());
            }
            // 実 AWS と同じく、更新した stack のタグは送った template の hash になる
            let mut stacks = self.stacks.borrow_mut();
            let description = stacks.get_mut(&stack.name).expect("stack");
            description.tags = vec![(TEMPLATE_HASH_TAG.to_string(), stack.template_hash())];
            if self.stack_updates_code {
                let mut code = self.code.borrow_mut();
                for name in &self.functions {
                    code.insert(name.clone(), IMAGE.to_string());
                }
            }
            Ok(())
        }

        async fn add_consumer_tag(&self, _region: &str, stack_arn: &str, slug: &str) -> Result<()> {
            self.call(format!("add_consumer_tag {stack_arn} {slug}"));
            Ok(())
        }

        async fn container_template(
            &self,
            _ctx: &Context,
            c: &ContainerContext,
            _sink: &mut dyn Sink,
        ) -> Result<(StackTemplate, Option<String>)> {
            self.call("container_template".to_string());
            let image_hash = (!self.no_image).then(|| IMAGE.to_string());
            Ok((self.template(c), image_hash))
        }

        async fn repository_uri(&self, _c: &ContainerContext) -> Result<Option<String>> {
            Ok(self.repository.clone())
        }

        async fn sync_image(&self, c: &ContainerContext) -> Result<()> {
            self.call(format!("sync_image {}", c.name));
            Ok(())
        }
    }

    impl LambdaApi for Fake {
        async fn state(&self, name: &str) -> Result<HandlerState> {
            Ok(HandlerState {
                last_update_status: self
                    .functions
                    .contains(name)
                    .then(|| "Successful".to_string()),
                code_sha256: self.code.borrow().get(name).cloned(),
            })
        }

        async fn update_code(
            &self,
            name: &str,
            image_uri: &str,
        ) -> std::result::Result<UpdatedFunction, UpdateCodeError> {
            self.call(format!("update_code {name} {image_uri}"));
            let (_, digest) = image_uri.split_once("@sha256:").expect("digest の URI");
            self.code
                .borrow_mut()
                .insert(name.to_string(), digest.to_string());
            Ok(UpdatedFunction::default())
        }

        async fn environment(&self, name: &str) -> Result<BTreeMap<String, String>> {
            Ok(self.env.borrow().get(name).cloned().unwrap_or_default())
        }

        async fn update_environment(
            &self,
            name: &str,
            env: &BTreeMap<String, String>,
        ) -> Result<()> {
            self.call(format!(
                "update_environment {name} DEPLOY_HASH={}",
                env.get("DEPLOY_HASH").map(String::as_str).unwrap_or("")
            ));
            self.env.borrow_mut().insert(name.to_string(), env.clone());
            Ok(())
        }
    }

    impl SecretStore for Fake {
        async fn read(&self, view: &SecretsContext) -> Result<ManagedSecrets> {
            let stored = self.secrets.borrow().get(&view.pocket_key).cloned();
            Ok(stored.unwrap_or_default())
        }

        async fn update(&self, view: &SecretsContext, secrets: &ManagedSecrets) -> Result<()> {
            self.call(format!("update_secrets {}", view.pocket_key));
            if self.keep_secrets {
                self.secrets
                    .borrow_mut()
                    .insert(view.pocket_key.clone(), secrets.clone());
            }
            Ok(())
        }

        async fn delete_keys(
            &self,
            _view: &SecretsContext,
            _keys: &BTreeSet<String>,
        ) -> Result<()> {
            Ok(())
        }

        async fn user_secret_exists(
            &self,
            _name: &str,
            _store: StoreType,
            _region: &str,
        ) -> Result<bool> {
            Ok(true)
        }
    }

    #[derive(Default)]
    struct Recorder(Vec<(Style, String)>);

    impl Sink for Recorder {
        fn emit(&mut self, _stream: Stream, style: Style, text: &str) {
            self.0.push((style, text.to_string()));
        }
    }

    impl Recorder {
        fn texts(&self, style: Style) -> Vec<&str> {
            self.0
                .iter()
                .filter(|(s, _)| *s == style)
                .map(|(_, text)| text.as_str())
                .collect()
        }
    }

    fn deploy(fake: &Fake) -> ContainerDeploy<'_, Fake, Fake, Fake> {
        let quick = WaitOptions {
            attempts: 3,
            interval: std::time::Duration::ZERO,
            timeout_secs: 1,
        };
        ContainerDeploy {
            aws: fake,
            lambda: fake,
            store: fake,
            waits: Waits {
                vpc: quick,
                stack: quick,
                lambda: WaitUpdate {
                    interval: std::time::Duration::from_millis(1),
                    attempts: 3,
                },
            },
        }
    }

    fn toml(extra: &str) -> String {
        format!(
            r#"
[general]
region = "ap-southeast-1"
project_name = "testprj"
stages = ["prod"]
{extra}
[container.main]
dockerfile_path = "Dockerfile"
envs = {{ DEPLOY_HASH = "new" }}

[container.main.secrets.managed]
SECRET_KEY = {{ type = "password" }}

[container.main.handlers.wsgi]
command = "a.b"

[container.main.handlers.worker]
command = "a.c"
"#
        )
    }

    /// main.wsgi を cloudfront の lambda route に載せる (origin verify の対象にする)
    const LAMBDA_ROUTE: &str = r#"
[s3]

[cloudfront.web]
routes = [{ is_default = true, type = "lambda", handler = "main.wsgi" }]

[container.main.handlers.wsgi.apigateway]
"#;
    const SHARED_SECRETS: &str = "prod-testprj-pocket";

    const EXTERNAL_VPC: &str = "[vpc]\nref = \"shared\"\nmanage = false\n";
    const MANAGED_VPC: &str = "[vpc]\nref = \"own\"\nzone_suffixes = [\"a\"]\n";
    const STACK: &str = "prod-testprj-container-main";
    const SECRETS: &str = "prod-testprj-main-pocket";

    fn main(ctx: &Context) -> &ContainerContext {
        ctx.container.get("main").expect("container")
    }

    #[tokio::test]
    async fn test_deploy_init_without_vpc_only_syncs_image() {
        let ctx = context_from_toml(&toml(""), "prod");
        let fake = Fake::default();
        deploy(&fake).deploy_init(main(&ctx)).await.unwrap();
        assert_eq!(*fake.calls.borrow(), vec!["sync_image main"]);
    }

    #[tokio::test]
    async fn test_deploy_init_checks_external_vpc_and_tags_consumer() {
        let ctx = context_from_toml(&toml(EXTERNAL_VPC), "prod");
        let c = main(&ctx);
        let vpc = vpc_stack::stack_name(c.vpc.as_ref().expect("vpc"));

        let fake = Fake::default();
        let error = deploy(&fake).deploy_init(c).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("外部 VPC スタック '{vpc}' が見つかりません。")
        );

        let fake = Fake::default().with_stack(&vpc, "CREATE_COMPLETE", &[]);
        let error = deploy(&fake).deploy_init(c).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("VPC '{vpc}' は共有が許可されていません (sharable = true が必要です)")
        );

        let fake =
            Fake::default().with_stack(&vpc, "CREATE_COMPLETE", &[("pocket:sharable", "true")]);
        deploy(&fake).deploy_init(c).await.unwrap();
        assert_eq!(
            *fake.calls.borrow(),
            vec![
                "sync_image main".to_string(),
                format!("add_consumer_tag arn:stack/{vpc} {}", c.slug),
            ]
        );
    }

    #[tokio::test]
    async fn test_create_orders_secrets_before_stack() {
        let ctx = context_from_toml(&toml(""), "prod");
        assert_eq!(container_stack::stack_name(main(&ctx)), STACK);
        let fake = Fake::default();
        let mut sink = Recorder::default();
        let reloaded = RefCell::new(false);
        deploy(&fake)
            .create(&ctx, "main", &mut sink, || {
                *reloaded.borrow_mut() = true;
                Ok(ctx.clone())
            })
            .await
            .unwrap();
        assert_eq!(
            *fake.calls.borrow(),
            vec![
                format!("update_secrets {SECRETS}"),
                "container_template".to_string(),
                format!("create_stack {STACK}"),
            ]
        );
        // template は secret の用意の後に作り直した Context から描く
        assert!(*reloaded.borrow());
        assert_eq!(
            sink.texts(Style::Plain),
            vec![
                "Creating secrets ...",
                "Creating cloudformation stack for container ..."
            ]
        );
    }

    /// authorizer を付ける handler があるのに origin verify の secret が store に無ければ、
    /// stack を書く前に止まる (どの request も通さない authorizer を deploy しない)
    #[tokio::test]
    async fn test_create_and_update_stop_without_origin_verify_secret() {
        let ctx = context_from_toml(&toml(LAMBDA_ROUTE), "prod");
        assert!(main(&ctx).use_origin_verify);
        // 書いた secret を覚えない store = 用意の後も secret が読めない
        let fake = Fake::default();
        let error = deploy(&fake)
            .create(&ctx, "main", &mut Recorder::default(), || Ok(ctx.clone()))
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("POCKET_ORIGIN_VERIFY_SECRET"),
            "{error}"
        );
        let fake_update = Fake::default().with_stack(STACK, "UPDATE_COMPLETE", &[]);
        let error = deploy(&fake_update)
            .update(&ctx, "main", &mut Recorder::default(), || Ok(ctx.clone()))
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("POCKET_ORIGIN_VERIFY_SECRET"),
            "{error}"
        );
        for calls in [fake.calls.borrow(), fake_update.calls.borrow()] {
            assert!(
                calls.iter().all(|call| call.starts_with("update_secrets ")),
                "template の描画・stack・Lambda に触れている: {calls:?}"
            );
        }
    }

    #[tokio::test]
    async fn test_create_proceeds_with_origin_verify_secret() {
        let ctx = context_from_toml(&toml(LAMBDA_ROUTE), "prod");
        let fake = Fake {
            keep_secrets: true,
            ..Default::default()
        };
        deploy(&fake)
            .create(&ctx, "main", &mut Recorder::default(), || Ok(ctx.clone()))
            .await
            .unwrap();
        assert_eq!(
            *fake.calls.borrow(),
            vec![
                format!("update_secrets {SHARED_SECRETS}"),
                format!("update_secrets {SECRETS}"),
                "container_template".to_string(),
                format!("create_stack {STACK}"),
            ]
        );
        let stored = fake.secrets.borrow();
        assert!(stored[SHARED_SECRETS]
            .get(template_secrets::ORIGIN_VERIFY_SECRET_KEY)
            .is_some_and(Json::is_string));
    }

    /// 専用の origin verify の secret は container store の値を見る。共有の store に値が
    /// あっても代用しない
    #[tokio::test]
    async fn test_dedicated_origin_verify_secret_is_required_in_container_store() {
        let route = LAMBDA_ROUTE.replace(
            "[cloudfront.web]",
            "[cloudfront.web]\ndedicated_origin_verify_secret = true",
        );
        let ctx = context_from_toml(&toml(&route), "prod");
        assert!(main(&ctx).dedicated_origin_verify);
        let fake = Fake::default();
        let key = template_secrets::ORIGIN_VERIFY_SECRET_KEY;
        let value = |text: &str| {
            let mut secrets = ManagedSecrets::new();
            secrets.insert(key.to_string(), Json::from(text));
            secrets
        };
        fake.secrets
            .borrow_mut()
            .insert(SHARED_SECRETS.to_string(), value("shared"));
        let check = deploy(&fake)
            .require_origin_verify_secret(&ctx, main(&ctx))
            .await;
        assert!(check.unwrap_err().to_string().contains(key));
        fake.secrets
            .borrow_mut()
            .insert(SECRETS.to_string(), value("own"));
        deploy(&fake)
            .require_origin_verify_secret(&ctx, main(&ctx))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_create_waits_for_managed_vpc() {
        let ctx = context_from_toml(&toml(MANAGED_VPC), "prod");
        let vpc = vpc_stack::stack_name(main(&ctx).vpc.as_ref().expect("vpc"));
        // VPC の stack が完成しないうちは secret にも stack にも手を付けない
        let fake = Fake::default().with_stack(&vpc, "CREATE_IN_PROGRESS", &[]);
        let result = deploy(&fake)
            .create(&ctx, "main", &mut Recorder::default(), || Ok(ctx.clone()))
            .await;
        assert!(result.is_err());
        assert!(fake.calls.borrow().is_empty(), "{:?}", fake.calls);

        let fake = Fake::default().with_stack(&vpc, "CREATE_COMPLETE", &[]);
        deploy(&fake)
            .create(&ctx, "main", &mut Recorder::default(), || Ok(ctx.clone()))
            .await
            .unwrap();
        assert!(fake
            .calls
            .borrow()
            .contains(&format!("create_stack {STACK}")));
    }

    /// template が変わっていれば stack を更新し、image は stack の更新で切り替わる
    /// (stack の前に `update_function_code` を呼ばない)
    #[tokio::test]
    async fn test_update_switches_image_by_stack_update() {
        let ctx = context_from_toml(&toml(""), "prod");
        let c = main(&ctx);
        let wsgi = c.handlers.get("wsgi").unwrap().function_name.clone();
        let fake = Fake {
            repository: Some("123.dkr.ecr/repo".to_string()),
            functions: BTreeSet::from([wsgi.clone()]),
            template_body: "Resources: {}\n".to_string(),
            stack_updates_code: true,
            ..Default::default()
        }
        .with_code(&wsgi, "olddigest")
        .with_stack(STACK, "UPDATE_COMPLETE", &[(TEMPLATE_HASH_TAG, "stale")]);
        let mut sink = Recorder::default();
        deploy(&fake)
            .update(&ctx, "main", &mut sink, || Ok(ctx.clone()))
            .await
            .unwrap();
        assert_eq!(
            *fake.calls.borrow(),
            vec![
                format!("update_secrets {SECRETS}"),
                "container_template".to_string(),
                format!("update_stack {STACK}"),
                format!("update_environment {wsgi} DEPLOY_HASH=new"),
            ]
        );
        assert!(sink
            .texts(Style::Plain)
            .contains(&"function worker was not found and skipped."));
    }

    /// template が同じでも、ECR の今の image で動いていない function だけ image を差し替える
    /// (stack の外で差し替えられた image の修復)
    #[tokio::test]
    async fn test_update_repairs_only_functions_running_another_image() {
        let ctx = context_from_toml(&toml(""), "prod");
        let c = main(&ctx);
        let wsgi = c.handlers.get("wsgi").unwrap().function_name.clone();
        let worker = c.handlers.get("worker").unwrap().function_name.clone();
        let fake = Fake {
            repository: Some("123.dkr.ecr/repo".to_string()),
            functions: BTreeSet::from([wsgi.clone(), worker.clone()]),
            template_body: "Resources: {}\n".to_string(),
            ..Default::default()
        }
        .with_code(&wsgi, "olddigest")
        .with_code(&worker, IMAGE);
        let hash = fake.template(c).template_hash();
        let fake = fake.with_stack(STACK, "UPDATE_COMPLETE", &[(TEMPLATE_HASH_TAG, &hash)]);
        for name in [&wsgi, &worker] {
            let env = BTreeMap::from([("DEPLOY_HASH".to_string(), "new".to_string())]);
            fake.env.borrow_mut().insert(name.clone(), env);
        }
        deploy(&fake)
            .update(&ctx, "main", &mut Recorder::default(), || Ok(ctx.clone()))
            .await
            .unwrap();
        assert_eq!(
            *fake.calls.borrow(),
            vec![
                format!("update_secrets {SECRETS}"),
                "container_template".to_string(),
                format!("update_code {wsgi} 123.dkr.ecr/repo@sha256:{IMAGE}"),
            ]
        );
        assert_eq!(fake.code.borrow()[&wsgi], IMAGE);
    }

    /// stack を更新しても function が別の image のままなら、stack の更新の後に差し替える
    #[tokio::test]
    async fn test_update_repairs_image_after_stack_update() {
        let ctx = context_from_toml(&toml(""), "prod");
        let c = main(&ctx);
        let wsgi = c.handlers.get("wsgi").unwrap().function_name.clone();
        let fake = Fake {
            repository: Some("123.dkr.ecr/repo".to_string()),
            functions: BTreeSet::from([wsgi.clone()]),
            template_body: "Resources: {}\n".to_string(),
            ..Default::default()
        }
        .with_code(&wsgi, "olddigest")
        .with_stack(STACK, "UPDATE_COMPLETE", &[(TEMPLATE_HASH_TAG, "stale")]);
        deploy(&fake)
            .update(&ctx, "main", &mut Recorder::default(), || Ok(ctx.clone()))
            .await
            .unwrap();
        assert_eq!(
            *fake.calls.borrow(),
            vec![
                format!("update_secrets {SECRETS}"),
                "container_template".to_string(),
                format!("update_stack {STACK}"),
                format!("update_code {wsgi} 123.dkr.ecr/repo@sha256:{IMAGE}"),
                format!("update_environment {wsgi} DEPLOY_HASH=new"),
            ]
        );
    }

    /// stack の更新が rollback したら、エラーで止まり、Lambda に直接は触れない
    /// (image は CloudFormation が前の digest へ戻す)
    #[tokio::test]
    async fn test_update_stops_when_stack_rolls_back() {
        let ctx = context_from_toml(&toml(""), "prod");
        let c = main(&ctx);
        let wsgi = c.handlers.get("wsgi").unwrap().function_name.clone();
        let fake = Fake {
            repository: Some("123.dkr.ecr/repo".to_string()),
            functions: BTreeSet::from([wsgi.clone()]),
            template_body: "Resources: {}\n".to_string(),
            stack_rolls_back: true,
            ..Default::default()
        }
        .with_code(&wsgi, "olddigest")
        .with_stack(STACK, "UPDATE_COMPLETE", &[(TEMPLATE_HASH_TAG, "stale")]);
        let error = deploy(&fake)
            .update(&ctx, "main", &mut Recorder::default(), || Ok(ctx.clone()))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("rolled back"), "{error}");
        assert_eq!(
            *fake.calls.borrow(),
            vec![
                format!("update_secrets {SECRETS}"),
                "container_template".to_string(),
                format!("update_stack {STACK}"),
            ]
        );
        assert_eq!(fake.code.borrow()[&wsgi], "olddigest");
    }

    /// 最初の照会より先に rollback が完了していても (待ちは成功と判定する)、エラーで止まり、
    /// 戻った image を差し替えない
    #[tokio::test]
    async fn test_update_stops_when_stack_rolled_back_before_first_describe() {
        let ctx = context_from_toml(&toml(""), "prod");
        let c = main(&ctx);
        let wsgi = c.handlers.get("wsgi").unwrap().function_name.clone();
        let fake = Fake {
            repository: Some("123.dkr.ecr/repo".to_string()),
            functions: BTreeSet::from([wsgi.clone()]),
            template_body: "Resources: {}\n".to_string(),
            stack_rolled_back_at_once: true,
            ..Default::default()
        }
        .with_code(&wsgi, "olddigest")
        .with_stack(STACK, "UPDATE_COMPLETE", &[(TEMPLATE_HASH_TAG, "stale")]);
        let error = deploy(&fake)
            .update(&ctx, "main", &mut Recorder::default(), || Ok(ctx.clone()))
            .await
            .unwrap_err();
        let error = error.to_string();
        assert!(error.contains("UPDATE_ROLLBACK_COMPLETE"), "{error}");
        assert!(error.contains("rollback された可能性"), "{error}");
        assert_eq!(
            *fake.calls.borrow(),
            vec![
                format!("update_secrets {SECRETS}"),
                "container_template".to_string(),
                format!("update_stack {STACK}"),
            ]
        );
        assert_eq!(fake.code.borrow()[&wsgi], "olddigest");
    }

    /// `:<stage>` の image が ECR に無ければ、stack にも Lambda にも書かずに止まる
    /// (tag の `ImageUri` の template を deploy しない)
    #[tokio::test]
    async fn test_create_and_update_stop_without_image() {
        let ctx = context_from_toml(&toml(""), "prod");
        let wsgi = main(&ctx)
            .handlers
            .get("wsgi")
            .unwrap()
            .function_name
            .clone();
        let fake = Fake {
            no_image: true,
            ..Default::default()
        };
        let error = deploy(&fake)
            .create(&ctx, "main", &mut Recorder::default(), || Ok(ctx.clone()))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("image :prod"), "{error}");
        let fake_update = Fake {
            no_image: true,
            repository: Some("123.dkr.ecr/repo".to_string()),
            functions: BTreeSet::from([wsgi.clone()]),
            ..Default::default()
        }
        .with_code(&wsgi, "olddigest")
        .with_stack(STACK, "UPDATE_COMPLETE", &[(TEMPLATE_HASH_TAG, "stale")]);
        let error = deploy(&fake_update)
            .update(&ctx, "main", &mut Recorder::default(), || Ok(ctx.clone()))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("image :prod"), "{error}");
        for calls in [fake.calls.borrow(), fake_update.calls.borrow()] {
            assert_eq!(
                *calls,
                vec![
                    format!("update_secrets {SECRETS}"),
                    "container_template".to_string()
                ]
            );
        }
    }

    #[tokio::test]
    async fn test_update_leaves_synced_stack_alone() {
        let ctx = context_from_toml(&toml(""), "prod");
        let c = main(&ctx);
        let fake = Fake {
            template_body: "Resources: {}\n".to_string(),
            ..Default::default()
        };
        let hash = fake.template(c).template_hash();
        let fake = fake.with_stack(STACK, "UPDATE_COMPLETE", &[(TEMPLATE_HASH_TAG, &hash)]);
        deploy(&fake)
            .update(&ctx, "main", &mut Recorder::default(), || Ok(ctx.clone()))
            .await
            .unwrap();
        assert_eq!(
            *fake.calls.borrow(),
            vec![
                format!("update_secrets {SECRETS}"),
                "container_template".to_string()
            ]
        );
    }

    #[tokio::test]
    async fn test_acm_warning_is_shown_before_stack_operation() {
        let extra = "";
        let text = toml(extra).replace(
            "[container.main.handlers.worker]",
            "[container.main.handlers.wsgi.apigateway]\ndomain = \"app.example.com\"\ncreate_records = false\n\n[container.main.handlers.worker]",
        );
        let ctx = context_from_toml(&text, "prod");
        let fake = Fake {
            template_body: "Resources: {}\n".to_string(),
            ..Default::default()
        };
        let mut sink = Recorder::default();
        deploy(&fake)
            .create(&ctx, "main", &mut sink, || Ok(ctx.clone()))
            .await
            .unwrap();
        assert_eq!(
            sink.texts(Style::Warning),
            vec![
                "You need to request ACM manually to complete stack events.",
                "See CloudFormation stack log.",
                "Probably, you need to request dns A record to WsgiRegionalDomainName",
            ]
        );
    }

    const OLD: &str = "Resources:\n  WsgiCertificate:\n    Type: AWS::CertificateManager::Certificate\n    Properties:\n      DomainName: a.example.com\n  Other:\n    Type: X\n";

    #[test]
    fn test_acm_not_required_without_manual_certificates() {
        assert!(!acm_manual_update_required(&[], None, OLD).unwrap());
    }

    #[test]
    fn test_acm_required_when_stack_is_new() {
        assert!(acm_manual_update_required(&["WsgiCertificate"], None, OLD).unwrap());
        assert!(acm_manual_update_required(&["WsgiCertificate"], Some(""), OLD).unwrap());
    }

    #[test]
    fn test_acm_required_when_certificate_is_added_or_changed() {
        let without = "Resources:\n  Other:\n    Type: X\n";
        assert!(acm_manual_update_required(&["WsgiCertificate"], Some(without), OLD).unwrap());
        let changed = OLD.replace("a.example.com", "b.example.com");
        assert!(acm_manual_update_required(&["WsgiCertificate"], Some(OLD), &changed).unwrap());
    }

    #[test]
    fn test_acm_not_required_when_only_other_resources_change() {
        let changed = OLD.replace("Type: X", "Type: Y");
        assert!(!acm_manual_update_required(&["WsgiCertificate"], Some(OLD), &changed).unwrap());
        // key の順や書式だけの違いは変更と見なさない
        let reordered = "Resources:\n  Other: {Type: X}\n  WsgiCertificate:\n    Properties: {DomainName: a.example.com}\n    Type: AWS::CertificateManager::Certificate\n";
        assert!(!acm_manual_update_required(&["WsgiCertificate"], Some(OLD), reordered).unwrap());
    }
}
