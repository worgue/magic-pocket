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

// ---- cloudfront-waf update ----

/// 項目を差し替えて使う、WAF の宣言が 2 つある project (`header` の key の並びと、web の
/// `enable_ip_set`)
struct WafProject {
    name: &'static str,
    /// `None` は `[container.main.secrets]` を書かない
    store: Option<&'static str>,
    web: &'static [&'static str],
    admin: &'static [&'static str],
    enable_ip_set: bool,
}

const G1: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const G2: &str = "2222222222222222222222222222222222222222222222222222222222222222";

impl WafProject {
    fn new(name: &'static str, web: &'static [&'static str]) -> Self {
        Self {
            name,
            store: Some("ssm"),
            web,
            admin: &[],
            enable_ip_set: true,
        }
    }

    fn body(&self) -> String {
        let rules = |keys: &[&str]| {
            let rules: Vec<String> = keys
                .iter()
                .map(|key| format!("{{ path = \"/api/*\", header = \"{key}\" }}"))
                .collect();
            rules.join(", ")
        };
        let secrets = match self.store {
            Some(store) => format!(
                "[container.main.secrets]\nstore = \"{store}\"\n\n\
                 [container.main.secrets.managed]\n\
                 SECRET_KEY = {{ type = \"password\", options = {{ length = 20 }} }}\n"
            ),
            None => String::new(),
        };
        format!(
            r#"
[s3]

[container.main]
dockerfile_path = "Dockerfile"

[container.main.handlers.wsgi]
command = "app.wsgi"

{secrets}
[cloudfront.web]
routes = [{{ is_default = true, origin_path = "/web" }}]

[cloudfront.web.waf]
enable_ip_set = {enable_ip_set}
managed_rule_groups = ["AWSManagedRulesCommonRuleSet"]
allow_rules = [{web}]

[cloudfront.admin]
routes = [{{ is_default = true, origin_path = "/admin" }}]

[cloudfront.admin.waf]
allow_rules = [{admin}]
"#,
            secrets = secrets,
            enable_ip_set = self.enable_ip_set,
            web = rules(self.web),
            admin = rules(self.admin),
        )
    }

    fn project(&self) -> Project {
        project(self.name, &self.body())
    }

    fn stack(&self, cloudfront: &str) -> String {
        format!("prod-{}-{cloudfront}-waf", self.name)
    }

    /// この宣言を deploy した後の WAF の stack を置く。本文は GetTemplate が返す形
    /// (ASCII 以外の文字が `?`) にする
    fn deployed(&self, values: &[(&str, &str)]) -> FakeCfn {
        let toml = format!(
            "[general]\nregion = \"{REGION}\"\nproject_name = \"{}\"\nstages = [\"prod\"]\n{}",
            self.name,
            self.body()
        );
        let context = crate::stack::testing::context_from_toml(&toml, "prod");
        let values: BTreeMap<String, String> = values
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect();
        let cfn = FakeCfn::new();
        for (_, cf) in context.cloudfront.iter() {
            let stack = crate::stack::cloudfront::waf_stack(cf, &values).expect("stack");
            cfn.put(&stack.name, "CREATE_COMPLETE", &stack.template_hash(), &[]);
            let body: String = stack
                .body
                .chars()
                .map(|c| if c.is_ascii() { c } else { '?' })
                .collect();
            cfn.set_body(&stack.name, &body);
        }
        cfn
    }
}

fn waf_cli(prj: &Project, cfn: &FakeCfn, secrets: &FakeSecrets, rules: &[Rule]) -> CliEnv {
    let mut all = rules.to_vec();
    all.extend(cfn.rules());
    all.extend(secrets.rules());
    prj.cli(crate::testing::mock_sdk(&all.iter().collect::<Vec<_>>()))
}

const WAF_UPDATE: [&str; 4] = ["cloudfront-waf", "update", "--stage", "prod"];

/// WAF の secret 2 つと、WAF と関係の無い宣言に無い key を持つ SSM
fn waf_ssm(name: &str) -> FakeSecrets {
    let secrets = FakeSecrets::new();
    secrets.put_ssm(&format!("/prod-{name}-pocket/G1"), G1);
    secrets.put_ssm(&format!("/prod-{name}-pocket/G2"), G2);
    secrets.put_ssm(&format!("/prod-{name}-pocket/OTHER"), "other");
    secrets
}

fn ssm_keys(secrets: &FakeSecrets, name: &str) -> Vec<String> {
    let prefix = format!("/prod-{name}-pocket/");
    let stored = secrets.ssm();
    stored
        .keys()
        .map(|key| key.strip_prefix(&prefix).expect("共有の store").to_string())
        .collect()
}

/// トークンの切り替え: G1,G2 → G2,G3
#[tokio::test(flavor = "multi_thread")]
async fn test_waf_update_switches_tokens() {
    let name = "wafsw";
    let cfn = WafProject::new(name, &["G1", "G2"]).deployed(&[("G1", G1), ("G2", G2)]);
    let new = WafProject::new(name, &["G2", "G3"]);
    let (prj, secrets, web) = (new.project(), waf_ssm(name), new.stack("web"));
    let before = cfn.body(&web);

    // --dry-run は何も書かず、差分と secret の名前だけを出す
    let mut args = WAF_UPDATE.to_vec();
    args.push("--dry-run");
    let out = ok(&waf_cli(&prj, &cfn, &secrets, &[]), &args).await;
    for message in [
        "作る secret: G3",
        "更新の後に消す secret: G1",
        "allow-1: path=/api/* AND header secret=G3",
        "[admin]",
        "差分はありません",
        "--dry-run のため反映しません",
    ] {
        assert!(out.stderr.contains(message), "{message}:\n{}", out.stderr);
    }
    let diff: Vec<&str> = out
        .stdout
        .lines()
        .filter(|line| line.starts_with(['-', '+']))
        .map(|line| line[1..].trim())
        .collect();
    assert_eq!(
        diff,
        [
            "SearchString: \"(managed secret G1)\"",
            "SearchString: \"(managed secret G2)\"",
            "SearchString: \"(managed secret G2)\"",
            "SearchString: \"(managed secret G3)\"",
        ],
        "{}",
        out.stdout
    );
    assert_eq!(cfn.writes(), Vec::<String>::new());
    assert_eq!(secrets.writes(), Vec::<String>::new());
    assert_eq!(cfn.body(&web), before);

    let applied = ok(&waf_cli(&prj, &cfn, &secrets, &[]), &WAF_UPDATE).await;
    // 更新するのは web の WAF の stack だけ。secret は、足した key と外した key だけに書く
    assert_eq!(cfn.writes(), [format!("UpdateStack {web}")]);
    assert_eq!(
        secrets.writes(),
        [
            format!("PutParameter /prod-{name}-pocket/G3"),
            format!("DeleteParameters /prod-{name}-pocket/G1"),
        ]
    );
    assert_eq!(ssm_keys(&secrets, name), ["G2", "G3", "OTHER"]);
    let stored = secrets.ssm();
    let value = |key: &str| stored[&format!("/prod-{name}-pocket/{key}")].value.clone();
    assert_eq!(
        (value("G2").as_str(), value("OTHER").as_str()),
        (G2, "other")
    );
    let g3 = value("G3");
    assert_eq!(g3.len(), 64);
    let body = cfn.body(&web).expect("body");
    assert!(body.contains(G2) && body.contains(&g3) && !body.contains(G1));
    // IPSet の定義は同じ (CloudFormation は IPSet を更新せず、登録済みの IP が残る)
    let ip_set = |body: &str| {
        let start = body.find("\n  IPSet:").expect("IPSet");
        body[start..body.find("\n  WebACL:").expect("WebACL")].to_string()
    };
    assert_eq!(ip_set(&body), ip_set(&before.expect("before")));
    // secret の値は、どちらの実行の出力にも出ない
    for out in [&out, &applied] {
        for secret in [G1, G2, g3.as_str()] {
            assert!(!out.stdout.contains(secret) && !out.stderr.contains(secret));
        }
    }

    // 2 回目は何も書かない
    cfn.clear_calls();
    secrets.clear_calls();
    ok(&waf_cli(&prj, &cfn, &secrets, &[]), &WAF_UPDATE).await;
    assert_eq!(cfn.writes(), Vec::<String>::new());
    assert_eq!(secrets.writes(), Vec::<String>::new());
}

/// Secrets Manager の store でも同じ。`header` 付きの rule が 0 件になっても、外した key を消す
#[tokio::test(flavor = "multi_thread")]
async fn test_waf_update_on_secrets_manager() {
    let sm = |web| WafProject {
        store: Some("sm"),
        ..WafProject::new("wafsm", web)
    };
    let cfn = sm(&["G1", "G2"]).deployed(&[("G1", G1), ("G2", G2)]);
    let secrets = FakeSecrets::new();
    let key = "prod-wafsm-pocket";
    let entry = |entry: serde_json::Value| serde_json::json!({"prod": {"wafsm": entry}});
    secrets.put_sm(
        key,
        &entry(serde_json::json!({"G1": G1, "G2": G2, "OTHER": "other"})).to_string(),
    );
    let stored =
        || -> serde_json::Value { serde_json::from_str(&secrets.sm()[key].string).expect("json") };

    let prj = sm(&["G2", "G3"]).project();
    ok(&waf_cli(&prj, &cfn, &secrets, &[]), &WAF_UPDATE).await;
    let g3 = stored()["prod"]["wafsm"]["G3"].clone();
    assert_eq!(g3.as_str().map(str::len), Some(64));
    assert_eq!(
        stored(),
        entry(serde_json::json!({"G2": G2, "OTHER": "other", "G3": g3}))
    );

    let none = sm(&[]);
    ok(&waf_cli(&none.project(), &cfn, &secrets, &[]), &WAF_UPDATE).await;
    assert_eq!(stored(), entry(serde_json::json!({"OTHER": "other"})));
    let body = cfn.body(&none.stack("web")).expect("body");
    assert!(!body.contains("Name: x-pocket-waf-allow"), "{body}");
}

/// `--name` は他の stack を更新せず、他の WAF がまだ使っている値を消さない
#[tokio::test(flavor = "multi_thread")]
async fn test_waf_update_by_name_keeps_values_used_by_others() {
    let name = "wafname";
    let both = |web, admin| WafProject {
        admin,
        ..WafProject::new(name, web)
    };
    let cfn = both(&["G1"], &["G1"]).deployed(&[("G1", G1)]);
    let new = both(&["G2"], &["G2"]);
    let (prj, secrets) = (new.project(), waf_ssm(name));
    let only = |target| [&WAF_UPDATE[..], &["--name", target]].concat();

    ok(&waf_cli(&prj, &cfn, &secrets, &[]), &only("web")).await;
    assert_eq!(cfn.writes(), [format!("UpdateStack {}", new.stack("web"))]);
    assert_eq!(ssm_keys(&secrets, name), ["G1", "G2", "OTHER"]);
    // 最後に使っていた WAF を更新したときに消す
    ok(&waf_cli(&prj, &cfn, &secrets, &[]), &only("admin")).await;
    assert_eq!(ssm_keys(&secrets, name), ["G2", "OTHER"]);

    for (target, message) in [
        ("nope", "cloudfront_waf 'nope' is not configured"),
        ("", "--name が空です"),
    ] {
        fail(&waf_cli(&prj, &cfn, &secrets, &[]), &only(target), message).await;
    }
}

/// waf 宣言を消して、まだ deploy していない cloudfront の WAF が使っている値も消さない
#[tokio::test(flavor = "multi_thread")]
async fn test_waf_update_keeps_values_used_by_undeclared_waf() {
    let name = "wafundecl";
    let old = WafProject {
        admin: &["G1"],
        ..WafProject::new(name, &["G1"])
    };
    let cfn = old.deployed(&[("G1", G1)]);
    let new = WafProject::new(name, &["G2"]);
    let body = new.body();
    let (body, _) = body.split_once("[cloudfront.admin.waf]").expect("admin");
    let (prj, secrets) = (project(name, body), waf_ssm(name));
    ok(&waf_cli(&prj, &cfn, &secrets, &[]), &WAF_UPDATE).await;
    assert_eq!(cfn.writes(), [format!("UpdateStack {}", new.stack("web"))]);
    assert_eq!(ssm_keys(&secrets, name), ["G1", "G2", "OTHER"]);
}

/// `[container.main.secrets]` の無い project で最後の `header` を外すと、secret の宣言が
/// 1 つも無くなる。それでも値を消す
#[tokio::test(flavor = "multi_thread")]
async fn test_waf_update_deletes_last_secret_without_declared_secrets() {
    let bare = |web| WafProject {
        store: None,
        ..WafProject::new("wafbare", web)
    };
    let cfn = bare(&["G1"]).deployed(&[("G1", G1)]);
    let secrets = FakeSecrets::new();
    let key = "prod-wafbare-pocket";
    let entry = |entry: serde_json::Value| serde_json::json!({"prod": {"wafbare": entry}});
    secrets.put_sm(key, &entry(serde_json::json!({"G1": G1})).to_string());
    let out = ok(
        &waf_cli(&bare(&[]).project(), &cfn, &secrets, &[]),
        &WAF_UPDATE,
    )
    .await;
    assert!(
        out.stderr
            .contains("使わなくなった secret を消しました (prod-wafbare-pocket): G1"),
        "{}",
        out.stderr
    );
    let stored: serde_json::Value = serde_json::from_str(&secrets.sm()[key].string).expect("json");
    assert_eq!(stored, entry(serde_json::json!({})));
}

/// 1 件でも更新できない stack があれば、どの対象にも書かない
#[tokio::test(flavor = "multi_thread")]
async fn test_waf_update_stops_before_writing() {
    let name = "wafstop";
    let new = WafProject::new(name, &["G2", "G3"]);
    let (prj, admin) = (new.project(), new.stack("admin"));
    for (status, message) in [
        (
            None,
            "stack がありません。先に `pocket deploy --stage prod`",
        ),
        (Some("UPDATE_IN_PROGRESS"), "stack が更新中です"),
        (Some("ROLLBACK_COMPLETE"), "stack が失敗した状態です"),
    ] {
        let cfn = WafProject::new(name, &["G1", "G2"]).deployed(&[("G1", G1), ("G2", G2)]);
        let secrets = waf_ssm(name);
        match status {
            Some(status) => cfn.put(&admin, status, "x", &[]),
            None => cfn.remove(&admin),
        }
        let error = fail(&waf_cli(&prj, &cfn, &secrets, &[]), &WAF_UPDATE, message).await;
        assert!(error.contains(&format!("admin ({admin})")), "{error}");
        assert_eq!(cfn.writes(), Vec::<String>::new());
        assert_eq!(secrets.writes(), Vec::<String>::new());
    }
}

/// 更新が rollback されたら secret を消さない。再実行すると最後まで済む
#[tokio::test(flavor = "multi_thread")]
async fn test_waf_update_keeps_secrets_when_stack_is_rolled_back() {
    use aws_sdk_cloudformation::operation::update_stack::UpdateStackOutput;

    let name = "wafroll";
    let cfn = WafProject::new(name, &["G1", "G2"]).deployed(&[("G1", G1), ("G2", G2)]);
    let new = WafProject::new(name, &["G2", "G3"]);
    let (prj, secrets) = (new.project(), waf_ssm(name));
    // 受け付けたが、stack は元の template のまま (最初の照会より先に rollback が済んだ形)
    let web = new.stack("web");
    let rolled_back = mock!(aws_sdk_cloudformation::Client::update_stack)
        .match_requests(move |request| request.stack_name() == Some(web.as_str()))
        .then_output(|| UpdateStackOutput::builder().build());
    let error = fail(
        &waf_cli(&prj, &cfn, &secrets, std::slice::from_ref(&rolled_back)),
        &WAF_UPDATE,
        "更新した template になっていません",
    )
    .await;
    assert!(error.contains("secret は消していません"), "{error}");
    assert_eq!(rolled_back.num_calls(), 1);
    assert_eq!(ssm_keys(&secrets, name), ["G1", "G2", "G3", "OTHER"]);
    let g3 = secrets.ssm()[&format!("/prod-{name}-pocket/G3")].clone();

    ok(&waf_cli(&prj, &cfn, &secrets, &[]), &WAF_UPDATE).await;
    assert_eq!(ssm_keys(&secrets, name), ["G2", "G3", "OTHER"]);
    assert_eq!(secrets.ssm()[&format!("/prod-{name}-pocket/G3")], g3);
}

/// WAF の更新の後に secret を消せなかったときは、残った key と次の手を出す
#[tokio::test(flavor = "multi_thread")]
async fn test_waf_update_reports_secret_left_behind() {
    use aws_sdk_ssm::operation::delete_parameters::DeleteParametersError;
    use aws_sdk_ssm::types::error::InternalServerError;

    let name = "wafleft";
    let cfn = WafProject::new(name, &["G1", "G2"]).deployed(&[("G1", G1), ("G2", G2)]);
    let new = WafProject::new(name, &["G2"]);
    let secrets = waf_ssm(name);
    let broken = mock!(aws_sdk_ssm::Client::delete_parameters).then_error(|| {
        DeleteParametersError::InternalServerError(InternalServerError::builder().build())
    });
    let error = fail(
        &waf_cli(
            &new.project(),
            &cfn,
            &secrets,
            std::slice::from_ref(&broken),
        ),
        &WAF_UPDATE,
        "使わなくなった secret を消せませんでした (prod-wafleft-pocket): G1",
    )
    .await;
    assert!(error.contains("`pocket deploy` が消します"), "{error}");
    assert!(broken.num_calls() >= 1);
    assert_eq!(cfn.writes(), [format!("UpdateStack {}", new.stack("web"))]);
}

/// IPSet ごと消える変更は、差分に出る
#[tokio::test(flavor = "multi_thread")]
async fn test_waf_update_dry_run_shows_ip_set_removal() {
    let cfn = WafProject::new("wafip", &[]).deployed(&[]);
    let new = WafProject {
        enable_ip_set: false,
        ..WafProject::new("wafip", &[])
    };
    let args = [&WAF_UPDATE[..], &["--name", "web", "--dry-run"]].concat();
    let out = ok(
        &waf_cli(&new.project(), &cfn, &FakeSecrets::new(), &[]),
        &args,
    )
    .await;
    assert!(
        out.stdout.contains("-     Type: AWS::WAFv2::IPSet"),
        "{}",
        out.stdout
    );
    assert_eq!(cfn.writes(), Vec::<String>::new());
}
