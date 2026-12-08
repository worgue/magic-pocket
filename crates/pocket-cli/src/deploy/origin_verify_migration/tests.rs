//! 移行の判定・検査・移行コマンドのテスト。
//!
//! 手順は fake ([`FakeStacks`] / [`FakeStore`]) で確かめ、`pocket deploy` と
//! `pocket resource container update` が何も書かずに止まることは入口から通して確かめる
//! (rule に無い API を呼ぶと panic する)

use std::time::Duration;

use aws_sdk_s3::operation::put_bucket_policy::PutBucketPolicyOutput;
use aws_sdk_sts::operation::get_caller_identity::GetCallerIdentityOutput;
use aws_smithy_mocks::{mock, Rule};
use serde_json::{json, Value as Json};

use super::*;
use crate::deploy::cloudfront::CloudFrontWaits;
use crate::deploy::run::{self as deploy_run, DeployArgs};
use crate::deploy::stacks::fake::FakeStacks;
use crate::deploy::template_secrets::{self, ORIGIN_VERIFY_SECRET_KEY};
use crate::deploy::testing::FakeStore;
use crate::resource::{ContainerCommand, ContainerTarget, ResourceCommand, Stage};
use crate::stack::container::{container_stack, ContainerInputs};
use crate::stack::ops::WaitOptions;
use crate::stack::testing::context_from_toml;
use crate::status::sink::{Recorded, Stream};
use crate::testing::cfn::FakeCfn;
use crate::testing::s3::{BucketSettings, FakeS3};
use crate::testing::secrets::FakeSecrets;
use crate::testing::Project;

const STAGE: &str = "prod";
const WEB: &str = "prod-testprj-web-cloudfront";
const API: &str = "prod-testprj-api-cloudfront";
const ASSETS: &str = "prod-testprj-assets-cloudfront";
const CONTAINER: &str = "prod-testprj-container-main";
const SHARED_SECRETS: &str = "prod-testprj-pocket";

/// 前の版が deploy した cloudfront の template (lambda route の origin に secret header が無い)
const LEGACY: &str = "Origins:\n  - CustomOriginConfig:\n      HTTPSPort: 443\n";
/// secret header つきの template
const MIGRATED: &str = "Origins:\n  - CustomOriginConfig:\n      HTTPSPort: 443\n    \
     OriginCustomHeaders:\n      - HeaderName: \"X-Pocket-Origin-Verify\"\n";
/// lambda route の無い cloudfront の template
const S3_ONLY: &str = "Origins:\n  - S3OriginConfig: {}\n";

/// web (lambda route) と assets (S3 だけ) の cloudfront を持つ stage。`extra` は追記
fn toml(apigateway: &str, extra: &str) -> String {
    format!(
        r#"
[general]
region = "ap-southeast-1"
project_name = "testprj"
stages = ["prod"]

[s3]

[container.main]
dockerfile_path = "Dockerfile"

[container.main.handlers.wsgi]
command = "a.b"
apigateway = {apigateway}

[cloudfront.web]
routes = [{{ is_default = true, type = "lambda", handler = "main.wsgi" }}]

[cloudfront.assets]
routes = [{{ is_default = true, origin_path = "/assets" }}]
{extra}"#
    )
}

/// 2 つ目の lambda route の cloudfront
const SECOND_LAMBDA_CLOUDFRONT: &str = r#"
[cloudfront.api]
routes = [{ is_default = true, type = "lambda", handler = "main.wsgi" }]
"#;

/// bucket policy と KVS は記録だけする (この移行では中身を見ない)
#[derive(Default)]
struct FakeCloudFrontAws;

impl CloudFrontAws for FakeCloudFrontAws {
    async fn account_id(&self) -> Result<String> {
        Ok("123456789012".to_string())
    }

    async fn bucket_policy(&self, _region: &str, _bucket: &str) -> Result<Option<Json>> {
        Ok(None)
    }

    async fn put_bucket_policy(&self, _region: &str, _bucket: &str, _policy: &str) -> Result<()> {
        Ok(())
    }

    async fn delete_bucket_policy(&self, _region: &str, _bucket: &str) -> Result<()> {
        Ok(())
    }

    async fn delete_bucket_with_contents(&self, _region: &str, _bucket: &str) -> Result<()> {
        Ok(())
    }

    async fn kvs_etag(&self, _region: &str, _kvs_arn: &str) -> Result<String> {
        Ok("E0".to_string())
    }

    async fn kvs_put_key(
        &self,
        _region: &str,
        _kvs_arn: &str,
        _key: &str,
        _value: &str,
        _etag: &str,
    ) -> Result<()> {
        Ok(())
    }
}

struct World {
    ctx: Context,
    stacks: FakeStacks,
    aws: FakeCloudFrontAws,
    store: FakeStore,
}

impl World {
    fn new(toml_text: &str) -> Self {
        let stacks = FakeStacks::default();
        // 更新で渡された template を、deploy 済みの template として読み戻す
        stacks.record_templates.set(true);
        Self {
            ctx: context_from_toml(toml_text, STAGE),
            stacks,
            aws: FakeCloudFrontAws,
            store: FakeStore::default(),
        }
    }

    /// deploy 済みの cloudfront の stack を置く (template は今の描画と違う = 更新が要る)
    fn deployed(self, stack: &str, status: &str, template: &str) -> Self {
        self.stacks.put(
            stack,
            FakeStacks::description(status, "old", &[("DistributionId", "EDIST")]),
        );
        self.stacks.outputs.borrow_mut().insert(
            stack.to_string(),
            vec![("DistributionId".to_string(), "EDIST".to_string())],
        );
        self.stacks
            .templates
            .borrow_mut()
            .insert(stack.to_string(), template.to_string());
        self
    }

    fn with_secret(self, value: &str) -> Self {
        let store = self
            .store
            .with(SHARED_SECRETS, json!({ORIGIN_VERIFY_SECRET_KEY: value}));
        Self { store, ..self }
    }

    fn deploy(&self) -> CloudFrontDeploy<'_, FakeStacks, FakeCloudFrontAws, FakeStore> {
        let wait = WaitOptions {
            attempts: 3,
            interval: Duration::ZERO,
            timeout_secs: 0,
        };
        CloudFrontDeploy {
            stacks: &self.stacks,
            aws: &self.aws,
            store: &self.store,
            waits: CloudFrontWaits {
                stack: wait,
                delete: wait,
            },
        }
    }

    async fn pending(&self) -> Result<Vec<String>> {
        pending(&self.stacks, &self.ctx).await
    }

    async fn migrate(&self) -> (Result<()>, Recorded) {
        let mut sink = Recorded::default();
        let result = migrate(&self.deploy(), &self.ctx, STAGE, &mut sink, || {
            Ok(self.ctx.clone())
        })
        .await;
        (result, sink)
    }

    fn stored_secret(&self) -> Option<String> {
        self.store
            .secrets(SHARED_SECRETS)
            .get(ORIGIN_VERIFY_SECRET_KEY)
            .and_then(Json::as_str)
            .map(str::to_string)
    }
}

// ---- 判定 ----

#[tokio::test]
async fn test_pending_when_deployed_lambda_origin_has_no_header() {
    let world = World::new(&toml("{}", "")).deployed(WEB, "UPDATE_COMPLETE", LEGACY);
    assert_eq!(world.pending().await.unwrap(), ["web"]);
}

#[tokio::test]
async fn test_not_pending_when_header_exists_or_no_lambda_origin_or_no_stack() {
    // secret header を既に付けている
    let world = World::new(&toml("{}", "")).deployed(WEB, "UPDATE_COMPLETE", MIGRATED);
    assert!(world.pending().await.unwrap().is_empty());
    // deploy 済みの stack に lambda route がまだ無い (次の deploy が secret header つきで足す)
    let world = World::new(&toml("{}", "")).deployed(WEB, "UPDATE_COMPLETE", S3_ONLY);
    assert!(world.pending().await.unwrap().is_empty());
    // stack が無い (新規に作るので、最初から secret header が付く)
    let world = World::new(&toml("{}", ""));
    assert!(world.pending().await.unwrap().is_empty());
    // lambda route の無い cloudfront は、template を読みもしない
    let world = World::new(&toml("{}", "")).deployed(ASSETS, "UPDATE_COMPLETE", LEGACY);
    assert!(world.pending().await.unwrap().is_empty());
    assert!(!world
        .stacks
        .calls()
        .iter()
        .any(|call| call.contains(ASSETS)));
}

/// handler が全部 allow_direct でも、secret header の無い cloudfront は移行の対象
#[tokio::test]
async fn test_pending_ignores_allow_direct() {
    let world =
        World::new(&toml("{ allow_direct = true }", "")).deployed(WEB, "UPDATE_COMPLETE", LEGACY);
    assert!(!world.ctx.container.get("main").unwrap().use_origin_verify);
    assert_eq!(world.pending().await.unwrap(), ["web"]);
}

#[tokio::test]
async fn test_pending_errors_while_stack_is_updating() {
    let world = World::new(&toml("{}", "")).deployed(WEB, "UPDATE_IN_PROGRESS", LEGACY);
    let error = world.pending().await.unwrap_err();
    assert!(error.to_string().contains("更新中"), "{error}");
}

#[tokio::test]
async fn test_pending_lists_only_cloudfronts_without_header() {
    let world = World::new(&toml("{}", SECOND_LAMBDA_CLOUDFRONT))
        .deployed(WEB, "UPDATE_COMPLETE", MIGRATED)
        .deployed(API, "UPDATE_COMPLETE", LEGACY);
    assert_eq!(world.pending().await.unwrap(), ["api"]);
}

// ---- 検査 ----

#[tokio::test]
async fn test_check_stops_with_command_and_stage() {
    let world = World::new(&toml("{}", "")).deployed(WEB, "UPDATE_COMPLETE", LEGACY);
    let error = check_with(&world.stacks, &world.ctx, STAGE)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("`pocket migrate-origin-verify --stage prod`"),
        "{error}"
    );
    assert!(error.contains(": web\n"), "{error}");
    assert!(error.contains("allow_direct = true"), "{error}");
    assert!(world.stacks.writes().is_empty());
    assert!(world.store.calls.borrow().is_empty());

    let world = World::new(&toml("{}", "")).deployed(WEB, "UPDATE_COMPLETE", MIGRATED);
    check_with(&world.stacks, &world.ctx, STAGE).await.unwrap();
}

// ---- 移行コマンド ----

/// secret が無ければ作り、cloudfront の stack だけを更新する (container には触れない)。
/// 2 回目は何も書かない
#[tokio::test]
async fn test_migrate_creates_secret_and_updates_only_cloudfront() {
    let world = World::new(&toml("{}", ""))
        .deployed(WEB, "UPDATE_COMPLETE", LEGACY)
        .deployed(ASSETS, "UPDATE_COMPLETE", S3_ONLY);
    let (result, sink) = world.migrate().await;
    result.unwrap();
    // secret は shared store に 1 回だけ作る
    assert_eq!(
        *world.store.calls.borrow(),
        [format!(
            "update {SHARED_SECRETS} {ORIGIN_VERIFY_SECRET_KEY}"
        )]
    );
    let secret = world.stored_secret().expect("secret");
    // 書いた stack は、移行が要る cloudfront の 1 つだけ
    assert_eq!(
        world.stacks.writes(),
        [format!("update ap-southeast-1 {WEB}")]
    );
    let template = world.stacks.templates.borrow()[WEB].clone();
    assert!(template.contains("HeaderName: \"X-Pocket-Origin-Verify\""));
    assert!(template.contains(&format!("HeaderValue: \"{secret}\"")));
    let out = sink.text(Stream::Stdout) + &sink.stderr();
    assert!(out.contains("`pocket deploy --stage prod`"), "{out}");

    // 移行の後は、検査を通る
    check_with(&world.stacks, &world.ctx, STAGE).await.unwrap();

    // 2 回目: 「不要」で、何も書かない
    let (result, sink) = world.migrate().await;
    result.unwrap();
    assert_eq!(world.stacks.writes().len(), 1);
    assert_eq!(world.store.calls.borrow().len(), 1);
    assert_eq!(world.stored_secret().as_deref(), Some(secret.as_str()));
    let out = sink.text(Stream::Stdout) + &sink.stderr();
    assert!(out.contains("移行は不要です"), "{out}");
}

/// 既にある secret は作り直さない
#[tokio::test]
async fn test_migrate_keeps_existing_secret() {
    let world =
        World::new(&toml("{}", ""))
            .with_secret("kept")
            .deployed(WEB, "UPDATE_COMPLETE", LEGACY);
    let (result, _) = world.migrate().await;
    result.unwrap();
    assert!(world.store.calls.borrow().is_empty());
    assert_eq!(world.stored_secret().as_deref(), Some("kept"));
    assert_eq!(
        world.stacks.writes(),
        [format!("update ap-southeast-1 {WEB}")]
    );
    assert!(world.stacks.templates.borrow()[WEB].contains("HeaderValue: \"kept\""));
}

/// 移行が要る cloudfront が無ければ、secret も stack も書かない
#[tokio::test]
async fn test_migrate_writes_nothing_when_not_needed() {
    for world in [
        World::new(&toml("{}", "")),
        World::new(&toml("{}", "")).deployed(WEB, "UPDATE_COMPLETE", MIGRATED),
    ] {
        let (result, _) = world.migrate().await;
        result.unwrap();
        assert!(world.stacks.writes().is_empty());
        assert!(world.store.calls.borrow().is_empty());
    }
}

/// 2 つのうち移行が要る 1 つだけを更新する
#[tokio::test]
async fn test_migrate_updates_only_pending_cloudfront() {
    let world = World::new(&toml("{}", SECOND_LAMBDA_CLOUDFRONT))
        .with_secret("kept")
        .deployed(WEB, "UPDATE_COMPLETE", MIGRATED)
        .deployed(API, "UPDATE_COMPLETE", LEGACY);
    let (result, _) = world.migrate().await;
    result.unwrap();
    assert_eq!(
        world.stacks.writes(),
        [format!("update ap-southeast-1 {API}")]
    );
}

/// 更新の後も deploy 済みの template に secret header が無ければ、成功にしない
#[tokio::test]
async fn test_migrate_fails_when_header_is_still_missing() {
    let world = World::new(&toml("{}", "")).deployed(WEB, "UPDATE_COMPLETE", LEGACY);
    // 更新しても deploy 済みの template が変わらない
    world.stacks.record_templates.set(false);
    let (result, _) = world.migrate().await;
    let error = result.unwrap_err().to_string();
    assert!(
        error.contains("secret header が付いていません: web"),
        "{error}"
    );
}

/// 移行の後に描く container の template は、両方の route に認可を付け、secret の sha256 だけを持つ
#[tokio::test]
async fn test_container_template_after_migration_has_authorizer_with_sha256() {
    let world = World::new(&toml("{}", "")).deployed(WEB, "UPDATE_COMPLETE", LEGACY);
    let (result, _) = world.migrate().await;
    result.unwrap();
    let secret = world.stored_secret().expect("secret");
    let sha256 =
        template_secrets::origin_verify_sha256(&world.store.secrets(SHARED_SECRETS)).expect("sha");
    let inputs = ContainerInputs {
        origin_verify_sha256: sha256.clone(),
        ..Default::default()
    };
    let c = world.ctx.container.get("main").expect("container");
    let stack = container_stack(c, None, None, None, &inputs).expect("stack");
    assert_eq!(stack.name, CONTAINER);
    assert_eq!(stack.body.matches("AuthorizationType: CUSTOM").count(), 2);
    assert!(stack
        .body
        .contains(&format!("\"ORIGIN_VERIFY_SHA256\": \"{sha256}\"")));
    assert!(!stack.body.contains(&secret));
}

// ---- 入口から: 何も書かずに止まる ----

/// 前の版が deploy した stage (cloudfront に secret header が無い) の AWS
struct LegacyStage {
    prj: Project,
    cfn: FakeCfn,
    secrets: FakeSecrets,
    s3: FakeS3,
}

impl LegacyStage {
    fn new() -> Self {
        let cfn = FakeCfn::new();
        cfn.put(WEB, "UPDATE_COMPLETE", "old", &[]);
        cfn.set_body(WEB, LEGACY);
        cfn.put(CONTAINER, "UPDATE_COMPLETE", "old", &[]);
        Self {
            prj: Project::new(&toml("{}", "")),
            cfn,
            secrets: FakeSecrets::new(),
            s3: FakeS3::new(),
        }
    }

    /// STS・CloudFormation・secret store・S3 だけに応える (ECR・Lambda・CodeBuild 等を呼べば panic)
    fn cli(&self) -> CliEnv {
        self.cli_with(&[])
    }

    /// [`Self::cli`] に、ほかの API の応答の rule を足したもの
    fn cli_with(&self, extra: &[Rule]) -> CliEnv {
        let identity = mock!(aws_sdk_sts::Client::get_caller_identity).then_output(|| {
            GetCallerIdentityOutput::builder()
                .account("123456789012")
                .build()
        });
        let mut rules = extra.to_vec();
        rules.push(identity);
        rules.extend(self.cfn.rules());
        rules.extend(self.secrets.rules());
        self.prj
            .cli(self.s3.sdk_with(&rules.iter().collect::<Vec<_>>()))
    }

    fn assert_nothing_written(&self) {
        assert_eq!(self.cfn.writes(), Vec::<String>::new());
        assert_eq!(self.secrets.writes(), Vec::<String>::new());
        assert_eq!(self.s3.all_calls(), Vec::<String>::new());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_deploy_stops_before_writing_anything() {
    let stage = LegacyStage::new();
    let cli = stage.cli();
    let args = DeployArgs {
        stage: STAGE.to_string(),
        promote: None,
        openpath: None,
        skip_frontend: false,
        yes: true,
    };
    let error = Box::pin(deploy_run::run(&cli, args, &mut Recorded::default()))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("`pocket migrate-origin-verify --stage prod`"),
        "{error}"
    );
    stage.assert_nothing_written();
}

#[tokio::test(flavor = "multi_thread")]
async fn test_resource_container_update_and_create_stop_before_writing_anything() {
    let stage = LegacyStage::new();
    let cli = stage.cli();
    let target = ContainerTarget {
        stage: Stage {
            stage: STAGE.to_string(),
        },
        container: None,
    };
    let mut sink = Recorded::default();
    for command in [
        ContainerCommand::Update(target.clone()),
        ContainerCommand::Create(target),
    ] {
        let command = ResourceCommand::Container { command };
        let error = Box::pin(crate::resource::run(&cli, command, &mut sink))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("pocket migrate-origin-verify"), "{error}");
    }
    stage.assert_nothing_written();
}

/// 入口から移行コマンドを通す: secret を作り、cloudfront の stack だけを更新する
#[tokio::test(flavor = "multi_thread")]
async fn test_migrate_command_from_entry() {
    let stage = LegacyStage::new();
    stage.cfn.put(
        WEB,
        "UPDATE_COMPLETE",
        "old",
        &[("DistributionId", "EDIST")],
    );
    stage.cfn.set_body(WEB, LEGACY);
    // cloudfront の更新の後に、bucket policy を合わせ直す (今は policy が無い)
    let put_policy = mock!(aws_sdk_s3::Client::put_bucket_policy)
        .match_requests(|request| request.bucket() == Some("prod-testprj-pocket"))
        .then_output(|| PutBucketPolicyOutput::builder().build());
    let mut rules = BucketSettings::default().get_rules();
    rules.push(put_policy.clone());
    let cli = stage.cli_with(&rules);
    let mut sink = Recorded::default();
    Box::pin(run(&cli, STAGE, &mut sink)).await.unwrap();
    assert_eq!(stage.cfn.writes(), [format!("UpdateStack {WEB}")]);
    let body = stage.cfn.body(WEB).expect("body");
    assert!(body.contains("HeaderName: \"X-Pocket-Origin-Verify\""));
    // secret は shared store に 1 つだけ作る (template の値と同じもの)
    let stored = stage.secrets.sm();
    assert_eq!(
        stored.keys().collect::<Vec<_>>(),
        [SHARED_SECRETS],
        "{:?}",
        stage.secrets.writes()
    );
    assert_eq!(put_policy.num_calls(), 1);

    // 2 回目は何も書かない
    stage.cfn.clear_calls();
    stage.secrets.clear_calls();
    Box::pin(run(&cli, STAGE, &mut sink)).await.unwrap();
    assert_eq!(stage.cfn.writes(), Vec::<String>::new());
    assert_eq!(stage.secrets.writes(), Vec::<String>::new());
    assert_eq!(put_policy.num_calls(), 1);
}
