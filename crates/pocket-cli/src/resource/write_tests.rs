//! `pocket resource` の書き込み系を、一時の project dir と差し替えた AWS の応答に対して
//! 入口 ([`run`]) から通すテスト (公開の入口の分岐・確認・文言)。
//!
//! 部品 (`deploy/*.rs`) の中身は `deploy::parts::tests` が見る。stack の作成は対象外
//! (`deploy` の各 module の単体テストにある)

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use aws_sdk_lambda::operation::get_function_configuration::GetFunctionConfigurationOutput;
use aws_sdk_lambda::operation::update_function_configuration::UpdateFunctionConfigurationOutput;
use aws_sdk_lambda::types::EnvironmentResponse;
use aws_smithy_mocks::{mock, Rule};
use clap::Parser;

use super::*;
use crate::status::sink::Recorded;
use crate::testing::cfn::FakeCfn;
use crate::testing::s3::{all_blocked, put_all_blocked, BucketSettings, FakeS3};
use crate::testing::secrets::FakeSecrets;
use crate::testing::Project;

const REGION: &str = "ap-southeast-1";

#[derive(Parser)]
#[command(name = "resource")]
struct Args {
    #[command(subcommand)]
    command: ResourceCommand,
}

fn project(name: &str, body: &str) -> Project {
    Project::new(&format!(
        "[general]\nregion = \"{REGION}\"\nproject_name = \"{name}\"\nstages = [\"prod\"]\n{body}"
    ))
}

/// 1 回の実行の出力
struct Out {
    stdout: String,
    stderr: String,
}

/// `pocket resource <args>` を実行する。失敗は、エラー文にそれまでの stderr を足した文字列
async fn run_resource(cli: &CliEnv, args: &[&str]) -> Result<Out, String> {
    let argv = std::iter::once("resource").chain(args.iter().copied());
    let parsed = Args::try_parse_from(argv).map_err(|e| e.to_string())?;
    let mut sink = Recorded::default();
    let result = run(cli, parsed.command, &mut sink).await;
    let out = Out {
        stdout: sink.stdout(),
        stderr: sink.stderr(),
    };
    match result {
        Ok(()) => Ok(out),
        Err(e) => Err(format!("Error: {e:#}\n{}", out.stderr)),
    }
}

async fn ok(cli: &CliEnv, args: &[&str]) -> Out {
    match run_resource(cli, args).await {
        Ok(out) => out,
        Err(error) => panic!("{args:?} が失敗した:\n{error}"),
    }
}

async fn fail(cli: &CliEnv, args: &[&str], needle: &str) -> String {
    match run_resource(cli, args).await {
        Ok(out) => panic!("{args:?} が成功した:\n{}", out.stderr),
        Err(error) => {
            assert!(error.contains(needle), "{needle:?} が無い:\n{error}");
            error
        }
    }
}

fn set<const N: usize>(keys: [&str; N]) -> BTreeSet<String> {
    keys.iter().map(|key| key.to_string()).collect()
}

/// rule を先に、fake を後ろに並べた [`CliEnv`]
fn cli(prj: &Project, s3: &FakeS3, rules: &[Rule]) -> CliEnv {
    let mut all = rules.to_vec();
    all.extend(FakeCfn::new().rules());
    prj.cli(s3.sdk_with(&all.iter().collect::<Vec<_>>()))
}

/// public access block だけが入った bucket の設定 (`[s3]` だけの宣言どおり)
fn private_settings() -> Vec<Rule> {
    BucketSettings {
        public_access_block: Some(all_blocked()),
        ..BucketSettings::default()
    }
    .get_rules()
}

// ---- s3 ----

#[tokio::test(flavor = "multi_thread")]
async fn test_s3_create_reconcile_and_destroy() {
    let prj = project("rss3", "\n[s3]\n");
    let bucket = "prod-rss3-pocket";
    let s3 = FakeS3::new();

    let (put_block, blocked) = put_all_blocked();
    let mut rules = vec![put_block];
    rules.extend(BucketSettings::default().get_rules());
    let out = ok(
        &cli(&prj, &s3, &rules),
        &["s3", "create", "--stage", "prod"],
    )
    .await;
    assert!(
        out.stderr.contains(&format!("Created: bucket {bucket}")),
        "{}",
        out.stderr
    );
    assert_eq!(s3.writes(), [format!("CreateBucket {bucket} [{REGION}]")]);
    assert_eq!(*blocked.lock().unwrap(), [bucket]);

    // 既にある bucket は設定を合わせるだけ
    s3.clear_calls();
    let existing = cli(&prj, &s3, &private_settings());
    let out = ok(&existing, &["s3", "create", "--stage", "prod"]).await;
    let reconciled = format!("Reconciled: bucket {bucket} (PAB / CORS / versioning / lifecycle)");
    assert!(out.stderr.contains(&reconciled), "{}", out.stderr);
    assert_eq!(s3.writes(), Vec::<String>::new());
    s3.put(bucket, "a.txt", b"x");

    // 断れば何も消さない (-y は無い)
    let declined = cli(&prj, &s3, &private_settings());
    declined.type_lines(&["n"]);
    let error = fail(&declined, &["s3", "destroy", "--stage", "prod"], "Aborted!").await;
    assert!(
        error.contains("S3バケットの全データが失われます。"),
        "{error}"
    );
    assert_eq!(
        declined.asked(),
        [format!("バケット '{bucket}' を削除しますか？ [y/N]: ")]
    );
    assert_eq!(s3.keys(bucket), set(["a.txt"]));
    assert_eq!(s3.writes(), Vec::<String>::new());

    let accepted = cli(&prj, &s3, &private_settings());
    accepted.type_lines(&["y"]);
    let out = ok(&accepted, &["s3", "destroy", "--stage", "prod"]).await;
    assert!(
        out.stderr.contains("S3 bucket was deleted."),
        "{}",
        out.stderr
    );
    assert!(!s3.bucket_exists(bucket));

    // bucket が無ければ、聞かずに終わる
    let missing = cli(&prj, &s3, &[]);
    let out = ok(&missing, &["s3", "destroy", "--stage", "prod"]).await;
    assert!(out.stderr.contains("No S3 bucket found."), "{}", out.stderr);
    assert_eq!(missing.asked(), Vec::<String>::new());
}

// ---- cloudfront prune ----

const PRUNE: &str = r#"
[s3]

[cloudfront.web]
[[cloudfront.web.routes]]
is_default = true
origin_path = "/web"

[[cloudfront.web.routes]]
path_pattern = "/assets/*"
versioning = "content_hash"
upload_dir = "build/assets"
"#;

#[tokio::test(flavor = "multi_thread")]
async fn test_prune_deletes_only_stale_keys() {
    let prj = project("rsprune", PRUNE);
    let bucket = "prod-rsprune-pocket";
    let s3 = FakeS3::with_bucket(bucket);
    prj.write("build/assets/js/app.123.js", "new");
    for key in [
        "assets/js/app.123.js",
        "assets/js/app.old.js",
        "assets/z.css",
        "web/index.html",
    ] {
        s3.put(bucket, key, b"x");
    }
    let prune = |extra: &[&'static str]| -> Vec<&'static str> {
        let mut args = vec!["cloudfront", "prune", "--stage", "prod"];
        args.extend_from_slice(extra);
        args
    };

    let out = ok(&cli(&prj, &s3, &[]), &prune(&["--dry-run"])).await;
    for message in [
        "[web] /assets/*: 旧版 2 件".to_string(),
        format!("  s3://{bucket}/assets/js/app.old.js"),
        "--dry-run のため削除しません (2 件)".to_string(),
    ] {
        assert!(out.stderr.contains(&message), "{message}:\n{}", out.stderr);
    }
    assert_eq!(s3.writes(), Vec::<String>::new());

    let declined = cli(&prj, &s3, &[]);
    declined.type_lines(&["n"]);
    fail(&declined, &prune(&[]), "Aborted!").await;
    assert_eq!(declined.asked(), ["上記 2 件を削除しますか？ [y/N]: "]);
    assert_eq!(s3.writes(), Vec::<String>::new());

    let out = ok(&cli(&prj, &s3, &[]), &prune(&["-y"])).await;
    assert!(
        out.stderr
            .contains(&format!("削除: s3://{bucket}/assets/z.css")),
        "{}",
        out.stderr
    );
    assert!(out.stderr.contains("2 件を削除しました"), "{}", out.stderr);
    assert_eq!(
        s3.keys(bucket),
        set(["assets/js/app.123.js", "web/index.html"])
    );
    let out = ok(&cli(&prj, &s3, &[]), &prune(&["-y"])).await;
    assert!(
        out.stderr.contains("削除対象の旧版はありません"),
        "{}",
        out.stderr
    );

    fail(
        &cli(&prj, &s3, &[]),
        &prune(&["--route", "/x/*"]),
        "route '/x/*' はアップロード対象 (build / upload_dir を持つ route) にありません",
    )
    .await;
}

/// build していない (upload_dir が無い) ときに全 key を旧版とみなさない
#[tokio::test(flavor = "multi_thread")]
async fn test_prune_stops_without_upload_dir() {
    let prj = project("rsprunenodir", PRUNE);
    let bucket = "prod-rsprunenodir-pocket";
    let s3 = FakeS3::with_bucket(bucket);
    s3.put(bucket, "assets/a.js", b"x");
    fail(
        &cli(&prj, &s3, &[]),
        &["cloudfront", "prune", "--stage", "prod", "-y"],
        "がありません。build の出力先を確認してください。",
    )
    .await;
    assert_eq!(s3.keys(bucket), set(["assets/a.js"]));
    assert_eq!(s3.writes(), Vec::<String>::new());
}

// ---- container secrets / reload-env ----

const SECRETS: &str = r#"
[container.main]
dockerfile_path = "Dockerfile"

[container.main.handlers.wsgi]
command = "app.wsgi"

[container.main.secrets]
store = "ssm"

[container.main.secrets.managed]
SECRET_KEY = { type = "password", options = { length = 20 } }
"#;

fn secrets_cli(prj: &Project, secrets: &FakeSecrets, rules: &[Rule]) -> CliEnv {
    let mut all = rules.to_vec();
    all.extend(secrets.rules());
    all.extend(FakeCfn::new().rules());
    prj.cli(crate::testing::mock_sdk(&all.iter().collect::<Vec<_>>()))
}

#[tokio::test(flavor = "multi_thread")]
async fn test_pocket_managed_secrets_create_and_delete() {
    let prj = project("rssecrets", SECRETS);
    let secrets = FakeSecrets::new();
    let name = "/prod-rssecrets-main-pocket/SECRET_KEY";
    let create = [
        "container",
        "secrets",
        "create-pocket-managed",
        "--stage",
        "prod",
    ];

    ok(&secrets_cli(&prj, &secrets, &[]), &create).await;
    // SSM の SecureString として、宣言した長さの値を置く
    let stored = secrets.ssm();
    assert_eq!(stored.keys().collect::<Vec<_>>(), [name]);
    let created = stored[name].clone();
    assert_eq!(created.kind, "SecureString");
    assert_eq!(created.value.len(), 20);
    assert_eq!(secrets.writes(), [format!("PutParameter {name}")]);

    // 既にあるものは作り直さない
    secrets.clear_calls();
    ok(&secrets_cli(&prj, &secrets, &[]), &create).await;
    assert_eq!(secrets.ssm()[name], created);
    assert_eq!(secrets.writes(), Vec::<String>::new());

    let listed = ok(
        &secrets_cli(&prj, &secrets, &[]),
        &["container", "secrets", "list", "--stage", "prod"],
    )
    .await;
    assert!(
        listed
            .stdout
            .contains("SECRET_KEY: password {'length': 20}\n  - CREATED\n"),
        "{}",
        listed.stdout
    );

    let delete = [
        "container",
        "secrets",
        "delete-pocket-managed",
        "--stage",
        "prod",
    ];
    let declined = secrets_cli(&prj, &secrets, &[]);
    declined.type_lines(&["n"]);
    let error = fail(&declined, &delete, "Aborted!").await;
    assert!(error.contains(" - SECRET_KEY (main)"), "{error}");
    assert_eq!(secrets.ssm()[name], created);
    assert_eq!(secrets.writes(), Vec::<String>::new());

    let accepted = secrets_cli(&prj, &secrets, &[]);
    accepted.type_lines(&["y"]);
    ok(&accepted, &delete).await;
    assert_eq!(secrets.writes(), [format!("DeleteParameters {name}")]);
    assert_eq!(secrets.ssm(), BTreeMap::new());
}

/// Lambda の function 1 つの環境変数 (読み取りと更新が連動する)
#[derive(Clone)]
struct LambdaEnv {
    function: String,
    variables: Arc<Mutex<BTreeMap<String, String>>>,
    updates: Arc<Mutex<usize>>,
}

impl LambdaEnv {
    fn new(function: &str, variables: &[(&str, &str)]) -> Self {
        let variables = variables
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect();
        Self {
            function: function.to_string(),
            variables: Arc::new(Mutex::new(variables)),
            updates: Arc::default(),
        }
    }

    fn variables(&self) -> BTreeMap<String, String> {
        self.variables.lock().unwrap().clone()
    }

    fn updates(&self) -> usize {
        *self.updates.lock().unwrap()
    }

    fn rules(&self) -> Vec<Rule> {
        use aws_sdk_lambda::types::{LastUpdateStatus, State};
        use aws_sdk_lambda::Client;

        let environment = |variables: BTreeMap<String, String>| {
            EnvironmentResponse::builder()
                .set_variables(Some(variables.into_iter().collect()))
                .build()
        };
        let (lambda, name) = (self.clone(), self.function.clone());
        let get = mock!(Client::get_function_configuration)
            .match_requests(move |request| request.function_name() == Some(name.as_str()))
            .then_compute_output(move |_| {
                GetFunctionConfigurationOutput::builder()
                    .environment(environment(lambda.variables()))
                    .state(State::Active)
                    .last_update_status(LastUpdateStatus::Successful)
                    .build()
            });
        let (lambda, name) = (self.clone(), self.function.clone());
        let update = mock!(Client::update_function_configuration)
            .match_requests(move |request| request.function_name() == Some(name.as_str()))
            .then_compute_output(move |request| {
                let variables = request
                    .environment()
                    .and_then(|environment| environment.variables())
                    .expect("variables");
                *lambda.variables.lock().unwrap() = variables
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                *lambda.updates.lock().unwrap() += 1;
                UpdateFunctionConfigurationOutput::builder().build()
            });
        vec![get, update]
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_reload_env_overlays_fresh_secrets() {
    let prj = project("rsreload", SECRETS);
    let secrets = FakeSecrets::new();
    secrets.put_ssm(
        "/prod-rsreload-main-pocket/SECRET_KEY",
        "fresh-secret-value-20",
    );
    let lambda = LambdaEnv::new(
        "prod-rsreload-pocket-main-wsgi",
        &[("KEEP", "1"), ("SECRET_KEY", "old")],
    );
    let cli = || secrets_cli(&prj, &secrets, &lambda.rules());

    let out = ok(&cli(), &["container", "status-env", "--stage", "prod"]).await;
    assert!(
        out.stderr
            .contains("  ~ SECRET_KEY (Lambda 値が古い、reload-env で更新)"),
        "{}",
        out.stderr
    );
    assert_eq!(lambda.updates(), 0);

    let out = ok(&cli(), &["container", "reload-env", "--stage", "prod"]).await;
    assert!(
        out.stderr
            .contains("[wsgi] env を更新しました (1/1 秘密値を反映、warm container は再生成)"),
        "{}",
        out.stderr
    );
    assert!(out.stderr.contains("  - SECRET_KEY"), "{}", out.stderr);
    // secret の値だけを差し替え、ほかの環境変数は残す
    let expected: BTreeMap<String, String> = [
        ("KEEP".to_string(), "1".to_string()),
        (
            "SECRET_KEY".to_string(),
            "fresh-secret-value-20".to_string(),
        ),
    ]
    .into();
    assert_eq!(lambda.variables(), expected);
    assert_eq!(lambda.updates(), 1);

    let out = ok(&cli(), &["container", "reload-env", "--stage", "prod"]).await;
    assert!(
        out.stderr
            .contains("[wsgi] 差分なし (handler 内 env は既に最新)"),
        "{}",
        out.stderr
    );
    assert_eq!(lambda.updates(), 1);
    let out = ok(&cli(), &["container", "status-env", "--stage", "prod"]).await;
    assert!(
        out.stderr
            .contains("drift なし。Lambda env と secrets は同期されています。"),
        "{}",
        out.stderr
    );

    fail(
        &cli(),
        &[
            "container",
            "reload-env",
            "--stage",
            "prod",
            "--handler",
            "x",
        ],
        "handler 'x' が見つかりません。利用可能: wsgi",
    )
    .await;
    assert_eq!(secrets.writes(), Vec::<String>::new());
}

// ---- 確認を断ると何もしない ----
//
// cloudfront-waf destroy は、対象の stack が在ることを確かめた後で質問する (stack が無ければ
// 質問せずに already deleted で終わる) ので、ここには入れない
// (`write::tests::test_waf_destroy_aborts_when_declined` が見ている)

#[tokio::test(flavor = "multi_thread")]
async fn test_edge_destroy_asks_first() {
    let prj = project("rsedge", PRUNE);
    let s3 = FakeS3::new();
    for (command, question) in [
        (
            "cloudfront",
            "stage 'prod' の CloudFront distribution を削除しますか？ [y/N]: ",
        ),
        (
            "cloudfront-keys",
            "stage 'prod' の CloudFront signing key リソースを削除しますか？\
             (署名済み URL が無効になります) [y/N]: ",
        ),
    ] {
        let declined = cli(&prj, &s3, &[]);
        declined.type_lines(&["n"]);
        fail(
            &declined,
            &[command, "destroy", "--stage", "prod"],
            "Aborted!",
        )
        .await;
        assert_eq!(declined.asked(), [question]);
        // 聞く前に AWS へ何も書かない
        assert_eq!(s3.writes(), Vec::<String>::new());
    }
}
