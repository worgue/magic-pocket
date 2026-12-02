//! s3 / cloudfront の部品: bucket の作成と設定の同期・削除、bucket policy、route の upload と
//! invalidation、managed_assets。
//!
//! S3 の object と bucket の有無は [`FakeS3`]、bucket の設定は読み取りの応答
//! ([`BucketSettings`]) と書き込みの rule、cloudfront の stack は [`FakeCfn`]、invalidation
//! (署名した HTTP) は [`HttpRecorder`] で受ける。stack の作成・更新と KVS の書き込みは
//! `deploy::cloudfront` の単体テストにある

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use aws_sdk_s3::operation::delete_bucket_cors::DeleteBucketCorsOutput;
use aws_sdk_s3::operation::delete_bucket_lifecycle::DeleteBucketLifecycleOutput;
use aws_sdk_s3::operation::delete_bucket_policy::DeleteBucketPolicyOutput;
use aws_sdk_s3::operation::put_bucket_cors::PutBucketCorsOutput;
use aws_sdk_s3::operation::put_bucket_lifecycle_configuration::PutBucketLifecycleConfigurationOutput;
use aws_sdk_s3::operation::put_bucket_policy::PutBucketPolicyOutput;
use aws_sdk_s3::operation::put_bucket_versioning::PutBucketVersioningOutput;
use aws_sdk_s3::operation::put_public_access_block::PutPublicAccessBlockOutput;
use aws_sdk_s3::types::{
    BucketVersioningStatus, CorsRule, ExpirationStatus, LifecycleExpiration, LifecycleRule,
    LifecycleRuleFilter, NoncurrentVersionExpiration,
};
use aws_sdk_s3::Client;
use aws_sdk_sts::operation::get_caller_identity::GetCallerIdentityOutput;
use aws_smithy_mocks::{mock, Rule};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::{fail, ok, status_of};
use crate::aws_util::Sdk;
use crate::testing::cfn::FakeCfn;
use crate::testing::http::HttpRecorder;
use crate::testing::s3::{all_blocked, BucketSettings, FakeS3};
use crate::testing::{mock_sdk, mock_sdk_at, no_orphans, Project};

const REGION: &str = "ap-southeast-1";
const ACCOUNT: &str = "123456789012";
const DISTRIBUTION: &str = "E2EDISTRIBUTION";

fn toml(project: &str, body: &str) -> String {
    format!(
        "[general]\nregion = \"{REGION}\"\nproject_name = \"{project}\"\nstages = [\"prod\"]\n{body}"
    )
}

fn bucket(project: &str) -> String {
    format!("prod-{project}-pocket")
}

fn set<const N: usize>(keys: [&str; N]) -> BTreeSet<String> {
    keys.iter().map(|key| key.to_string()).collect()
}

/// fake と rule を合わせた [`Sdk`] (rule を先に試す)
fn sdk(s3: &FakeS3, cfn: &FakeCfn, rules: &[Rule]) -> Sdk {
    let mut all = rules.to_vec();
    all.extend(cfn.rules());
    all.extend(no_orphans());
    s3.sdk_with(&all.iter().collect::<Vec<_>>())
}

// ---- S3 ----

const S3_FULL: &str = r#"
[s3]
versioning = true
cors = { cloudfront = ["web"], methods = ["GET", "PUT"] }
lifecycle_rules = [
    { id = "tmp", prefix = "tmp/", expiration_days = 7 },
    { id = "old", prefix = "", noncurrent_version_expiration_days = 30 },
]

[cloudfront.web]
[[cloudfront.web.routes]]
is_default = true
origin_path = "/web"
"#;

const S3_PLAIN: &str = r#"
[s3]

[cloudfront.web]
[[cloudfront.web.routes]]
is_default = true
origin_path = "/web"
"#;

fn full_cors() -> Vec<CorsRule> {
    let rule = CorsRule::builder()
        .allowed_origins("https://*.cloudfront.net")
        .allowed_methods("GET")
        .allowed_methods("PUT")
        .allowed_headers("*")
        .max_age_seconds(3600)
        .build()
        .expect("cors rule");
    vec![rule]
}

fn full_lifecycle() -> Vec<LifecycleRule> {
    let rule = |id: &str, prefix: &str| {
        LifecycleRule::builder()
            .id(id)
            .status(ExpirationStatus::Enabled)
            .filter(LifecycleRuleFilter::builder().prefix(prefix).build())
    };
    vec![
        rule("tmp", "tmp/")
            .expiration(LifecycleExpiration::builder().days(7).build())
            .build()
            .expect("lifecycle rule"),
        rule("old", "")
            .noncurrent_version_expiration(
                NoncurrentVersionExpiration::builder()
                    .noncurrent_days(30)
                    .build(),
            )
            .build()
            .expect("lifecycle rule"),
    ]
}

/// `S3_FULL` の設定が全部入った bucket (Python 版 CLI が同じ pocket.toml から作る bucket と同じ)
fn full_settings() -> BucketSettings {
    BucketSettings {
        public_access_block: Some(all_blocked()),
        cors: Some(full_cors()),
        versioning: Some(BucketVersioningStatus::Enabled),
        lifecycle: Some(full_lifecycle()),
        policy: None,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_bucket_create_writes_declared_settings() {
    let prj = Project::new(&toml("s3rs", S3_FULL));
    let bucket = bucket("s3rs");
    let (s3, cfn) = (FakeS3::new(), FakeCfn::new());
    let name = bucket.clone();
    let put_block = mock!(Client::put_public_access_block)
        .match_requests(move |request| {
            request.bucket() == Some(name.as_str())
                && request.public_access_block_configuration() == Some(&all_blocked())
        })
        .then_output(|| PutPublicAccessBlockOutput::builder().build());
    let name = bucket.clone();
    let put_cors = mock!(Client::put_bucket_cors)
        .match_requests(move |request| {
            let rules = request.cors_configuration().map(|c| c.cors_rules());
            request.bucket() == Some(name.as_str()) && rules == Some(full_cors().as_slice())
        })
        .then_output(|| PutBucketCorsOutput::builder().build());
    let name = bucket.clone();
    let put_versioning = mock!(Client::put_bucket_versioning)
        .match_requests(move |request| {
            let status = request.versioning_configuration().and_then(|v| v.status());
            request.bucket() == Some(name.as_str())
                && status == Some(&BucketVersioningStatus::Enabled)
        })
        .then_output(|| PutBucketVersioningOutput::builder().build());
    let name = bucket.clone();
    let put_lifecycle = mock!(Client::put_bucket_lifecycle_configuration)
        .match_requests(move |request| {
            let rules = request.lifecycle_configuration().map(|c| c.rules());
            request.bucket() == Some(name.as_str()) && rules == Some(full_lifecycle().as_slice())
        })
        .then_output(|| PutBucketLifecycleConfigurationOutput::builder().build());
    let mut rules = vec![
        put_block.clone(),
        put_cors.clone(),
        put_versioning.clone(),
        put_lifecycle.clone(),
    ];
    // bucket も設定もまだ無い
    rules.extend(BucketSettings::default().get_rules());
    let cli = prj.cli(sdk(&s3, &cfn, &rules));

    let out = ok(&cli, &["s3", "--stage", "prod"]).await;
    // bucket は region を指定して作る
    assert_eq!(s3.writes(), [format!("CreateBucket {bucket} [{REGION}]")]);
    for (rule, what) in [
        (&put_block, "public access block"),
        (&put_cors, "cors"),
        (&put_versioning, "versioning"),
        (&put_lifecycle, "lifecycle"),
    ] {
        assert_eq!(rule.num_calls(), 1, "{what}");
    }
    for message in [
        "Update public access block configuration",
        "CORS 設定を適用しました: ['https://*.cloudfront.net']",
        "Versioning を有効化しました",
        "Lifecycle ルールを適用しました: 2 件",
    ] {
        assert!(out.stderr.contains(message), "{message}:\n{}", out.stderr);
    }
}

/// 設定を外す: CORS と lifecycle は消え、versioning は Suspended になる
#[tokio::test(flavor = "multi_thread")]
async fn test_bucket_reconcile_removes_undeclared_settings() {
    let prj = Project::new(&toml("s3rs", S3_PLAIN));
    let bucket = bucket("s3rs");
    let (s3, cfn) = (FakeS3::with_bucket(&bucket), FakeCfn::new());
    let name = bucket.clone();
    let delete_cors = mock!(Client::delete_bucket_cors)
        .match_requests(move |request| request.bucket() == Some(name.as_str()))
        .then_output(|| DeleteBucketCorsOutput::builder().build());
    let name = bucket.clone();
    let put_versioning = mock!(Client::put_bucket_versioning)
        .match_requests(move |request| {
            let status = request.versioning_configuration().and_then(|v| v.status());
            request.bucket() == Some(name.as_str())
                && status == Some(&BucketVersioningStatus::Suspended)
        })
        .then_output(|| PutBucketVersioningOutput::builder().build());
    let name = bucket.clone();
    let delete_lifecycle = mock!(Client::delete_bucket_lifecycle)
        .match_requests(move |request| request.bucket() == Some(name.as_str()))
        .then_output(|| DeleteBucketLifecycleOutput::builder().build());
    let mut rules = vec![
        delete_cors.clone(),
        put_versioning.clone(),
        delete_lifecycle.clone(),
    ];
    rules.extend(full_settings().get_rules());
    let cli = prj.cli(sdk(&s3, &cfn, &rules));

    assert_eq!(status_of(&cli, "prod", "S3").await, "REQUIRE_UPDATE");
    let out = ok(&cli, &["s3", "--stage", "prod"]).await;
    for message in [
        "Public access block is already configured properly.",
        "CORS 設定を削除しました",
        "Versioning を Suspended にしました",
        "Lifecycle 設定を削除しました",
    ] {
        assert!(out.stderr.contains(message), "{message}:\n{}", out.stderr);
    }
    assert_eq!(
        (
            delete_cors.num_calls(),
            put_versioning.num_calls(),
            delete_lifecycle.num_calls()
        ),
        (1, 1, 1)
    );
    assert_eq!(s3.writes(), Vec::<String>::new()); // bucket は作り直さない
}

/// 宣言どおりの bucket (Python 版 CLI が作ったものと同じ設定) には何も書かない。
/// 書き込みの rule を置いていないので、書こうとすれば落ちる
#[tokio::test(flavor = "multi_thread")]
async fn test_bucket_in_sync_is_left_alone() {
    let cfn = FakeCfn::new();
    // 全部の設定を宣言した bucket
    let prj = Project::new(&toml("s3py", S3_FULL));
    let s3 = FakeS3::with_bucket(&bucket("s3py"));
    let cli = prj.cli(sdk(&s3, &cfn, &full_settings().get_rules()));
    assert_eq!(status_of(&cli, "prod", "S3").await, "COMPLETED");
    let out = ok(&cli, &["s3", "--stage", "prod"]).await;
    assert!(
        out.stderr
            .contains("Public access block is already configured properly."),
        "{}",
        out.stderr
    );
    assert!(!out.stderr.contains("しました"), "{}", out.stderr);
    assert!(
        !out.stderr.contains("Update public access block"),
        "{}",
        out.stderr
    );
    assert_eq!(s3.writes(), Vec::<String>::new());

    // 設定を宣言していない bucket (versioning は一度有効にすると Suspended が残る)
    let prj = Project::new(&toml("s3py", S3_PLAIN));
    let plain = BucketSettings {
        public_access_block: Some(all_blocked()),
        versioning: Some(BucketVersioningStatus::Suspended),
        ..BucketSettings::default()
    };
    let cli = prj.cli(sdk(&s3, &cfn, &plain.get_rules()));
    assert_eq!(status_of(&cli, "prod", "S3").await, "COMPLETED");
    let out = ok(&cli, &["s3", "--stage", "prod"]).await;
    assert!(!out.stderr.contains("しました"), "{}", out.stderr);
    assert_eq!(s3.writes(), Vec::<String>::new());
}

/// bucket が無いときの status
#[tokio::test(flavor = "multi_thread")]
async fn test_bucket_status_without_bucket() {
    let prj = Project::new(&toml("s3none", S3_FULL));
    let cli = prj.cli(sdk(&FakeS3::new(), &FakeCfn::new(), &[]));
    assert_eq!(status_of(&cli, "prod", "S3").await, "NOEXIST");
}

/// 一覧の 1 ページ (1000 件) を超える object と、version・delete marker を消してから bucket を消す
#[tokio::test(flavor = "multi_thread")]
async fn test_bucket_delete_removes_versions_across_pages() {
    let prj = Project::new(&toml("s3del", S3_FULL));
    let bucket = bucket("s3del");
    let (s3, cfn) = (FakeS3::with_bucket(&bucket), FakeCfn::new());
    for i in 0..1005 {
        s3.put(&bucket, &format!("bulk/{i:04}"), b"x");
    }
    // versioning が有効な bucket で上書きした object の古い version (一覧の 1 ページを超える)
    for i in 0..1005 {
        s3.add_version(&bucket, &format!("old/{i:04}"), "v1", false);
    }
    // doc.txt は 2 回上書きしてから消した状態 (今の object は無く、version と delete marker が残る)
    s3.add_version(&bucket, "doc.txt", "v1", false);
    s3.add_version(&bucket, "doc.txt", "v2", false);
    s3.add_version(&bucket, "doc.txt", "m1", true);
    let cli = prj.cli(sdk(&s3, &cfn, &[]));

    let out = ok(&cli, &["s3-delete", "--stage", "prod"]).await;
    assert_eq!(out.stdout, format!("{bucket}: deleted\n"));
    assert!(!s3.bucket_exists(&bucket));
    assert_eq!(
        s3.writes(),
        [
            format!("DeleteObjects {bucket}/bulk/0000..bulk/0999 (1000 件)"),
            format!("DeleteObjects {bucket}/bulk/1000,bulk/1001,bulk/1002,bulk/1003,bulk/1004"),
            format!("DeleteObjects {bucket}/old/0000@v1..old/0999@v1 (1000 件)"),
            format!(
                "DeleteObjects {bucket}/old/1000@v1,old/1001@v1,old/1002@v1,old/1003@v1,\
                 old/1004@v1,doc.txt@v1,doc.txt@v2,doc.txt@m1"
            ),
            format!("DeleteBucket {bucket}"),
        ]
    );
    // 一覧は、先頭の page を消しては取り直す (続きの token を使わない)。version の一覧も同じ
    assert_eq!(s3.calls("ListObjectsV2"), vec![format!("{bucket}/"); 2]);
    assert_eq!(s3.calls("ListObjectVersions"), vec![bucket.clone(); 2]);

    // 2 回目は何もしない
    s3.clear_calls();
    let out = ok(&cli, &["s3-delete", "--stage", "prod"]).await;
    assert_eq!(out.stdout, format!("{bucket}: not found\n"));
    assert_eq!(s3.writes(), Vec::<String>::new());
}

// ---- cloudfront: bucket policy ----

const CLOUDFRONT: &str = r#"
[s3]

[cloudfront.web]
managed_assets = "fonts"

[[cloudfront.web.routes]]
is_default = true
is_spa = true
origin_path = "/spa"
build = { dir = "dist", cmd = "sh build.sh" }

[[cloudfront.web.routes]]
path_pattern = "/assets/*"
versioning = "content_hash"
versioned_max_age = 3600
upload_dir = "build/assets"

[[cloudfront.web.routes]]
path_pattern = "/assetsx/*"
upload_dir = "build/assetsx"
"#;

/// deploy 済みと判定される cloudfront の stack (template の hash の tag と、distribution の
/// output) を置く
async fn place_cloudfront_stack(prj: &Project, cfn: &FakeCfn, project: &str) {
    let cli = prj.cli(mock_sdk(&[]));
    let template = ok(
        &cli,
        &[
            "cloudfront-template",
            "--stage",
            "prod",
            "--cloudfront",
            "web",
        ],
    )
    .await
    .stdout;
    assert!(
        template.contains("AWS::CloudFront::Distribution"),
        "{template}"
    );
    let hash = hex::encode(Sha256::digest(template.as_bytes()));
    cfn.put(
        &format!("prod-{project}-web-cloudfront"),
        "CREATE_COMPLETE",
        &hash[..16],
        &[("DistributionId", DISTRIBUTION)],
    );
}

fn caller_identity() -> Rule {
    mock!(aws_sdk_sts::Client::get_caller_identity)
        .then_output(|| GetCallerIdentityOutput::builder().account(ACCOUNT).build())
}

/// cloudfront.web が bucket policy に書く statement (`sid_project` は project 名の先頭を大文字にしたもの)
fn own_statement(sid_project: &str, bucket: &str) -> Value {
    json!({
        "Sid": format!("AllowCloudFrontReadOnlyProd{sid_project}Web"),
        "Effect": "Allow",
        "Principal": {"Service": "cloudfront.amazonaws.com"},
        "Action": "s3:GetObject",
        "Resource": format!("arn:aws:s3:::{bucket}/*"),
        "Condition": {"StringEquals": {
            "AWS:SourceArn": format!("arn:aws:cloudfront::{ACCOUNT}:distribution/{DISTRIBUTION}"),
        }},
    })
}

fn other_statement(bucket: &str) -> Value {
    json!({
        "Sid": "Other",
        "Effect": "Allow",
        "Principal": {"AWS": format!("arn:aws:iam::{ACCOUNT}:root")},
        "Action": "s3:ListBucket",
        "Resource": format!("arn:aws:s3:::{bucket}"),
    })
}

fn policy_of(statements: &[&Value]) -> Value {
    json!({"Version": "2012-10-17", "Statement": statements})
}

fn with_policy(policy: Option<&Value>) -> Vec<Rule> {
    BucketSettings {
        policy: policy.map(Value::to_string),
        ..BucketSettings::default()
    }
    .get_rules()
}

/// 書かれた policy を記録する PutBucketPolicy の rule
fn put_policy(bucket: &str) -> (Rule, Arc<Mutex<Vec<Value>>>) {
    let written = Arc::new(Mutex::new(Vec::new()));
    let (record, name) = (written.clone(), bucket.to_string());
    let rule = mock!(Client::put_bucket_policy)
        .match_requests(move |request| request.bucket() == Some(name.as_str()))
        .then_compute_output(move |request| {
            let policy = serde_json::from_str(request.policy().expect("policy")).expect("JSON");
            record.lock().unwrap().push(policy);
            PutBucketPolicyOutput::builder().build()
        });
    (rule, written)
}

const POST: [&str; 5] = ["cloudfront-post", "--stage", "prod", "--cloudfront", "web"];
const DELETE: [&str; 5] = [
    "cloudfront-delete",
    "--stage",
    "prod",
    "--cloudfront",
    "web",
];

#[tokio::test(flavor = "multi_thread")]
async fn test_bucket_policy_is_written_and_removed() {
    let project = "cfpol";
    let prj = Project::new(&toml(project, CLOUDFRONT));
    let bucket = bucket(project);
    let (s3, cfn) = (FakeS3::with_bucket(&bucket), FakeCfn::new());
    place_cloudfront_stack(&prj, &cfn, project).await;
    let stack = format!("prod-{project}-web-cloudfront");
    let (other, own) = (other_statement(&bucket), own_statement("Cfpol", &bucket));

    // 先にある他の statement は残して、自分の statement を足す
    let (put, written) = put_policy(&bucket);
    let mut rules = vec![caller_identity(), put.clone()];
    rules.extend(with_policy(Some(&policy_of(&[&other]))));
    let out = ok(&prj.cli(sdk(&s3, &cfn, &rules)), &POST).await;
    assert!(
        out.stderr
            .contains(&format!("Updating bucket policy for {bucket}.")),
        "{}",
        out.stderr
    );
    let both = policy_of(&[&other, &own]);
    assert_eq!(*written.lock().unwrap(), std::slice::from_ref(&both));

    // 2 回目は書かない (書き込みの rule を置いていない)
    let mut rules = vec![caller_identity()];
    rules.extend(with_policy(Some(&both)));
    let out = ok(&prj.cli(sdk(&s3, &cfn, &rules)), &POST).await;
    assert!(
        out.stderr
            .contains("Bucket policy is already configured properly."),
        "{}",
        out.stderr
    );

    // 削除: 自分の statement だけ外し、stack を消す (bucket は残す)
    let (put, written) = put_policy(&bucket);
    let mut rules = vec![caller_identity(), put.clone()];
    rules.extend(with_policy(Some(&both)));
    ok(&prj.cli(sdk(&s3, &cfn, &rules)), &DELETE).await;
    assert_eq!(*written.lock().unwrap(), [policy_of(&[&other])]);
    assert_eq!(cfn.writes(), [format!("DeleteStack {stack}")]);
    assert!(!cfn.exists(&stack));
    assert!(s3.bucket_exists(&bucket));
    assert_eq!(s3.writes(), Vec::<String>::new());
}

/// 自分の statement だけの policy (Python 版 CLI が書いたものと同じ) はそのまま残し、
/// 削除では policy ごと消す
#[tokio::test(flavor = "multi_thread")]
async fn test_own_bucket_policy_is_kept_and_deleted_as_a_whole() {
    let project = "cfpolpy";
    let prj = Project::new(&toml(project, CLOUDFRONT));
    let bucket = bucket(project);
    let (s3, cfn) = (FakeS3::with_bucket(&bucket), FakeCfn::new());
    place_cloudfront_stack(&prj, &cfn, project).await;
    let own_only = policy_of(&[&own_statement("Cfpolpy", &bucket)]);

    let mut rules = vec![caller_identity()];
    rules.extend(with_policy(Some(&own_only)));
    let out = ok(&prj.cli(sdk(&s3, &cfn, &rules)), &POST).await;
    assert!(
        out.stderr
            .contains("Bucket policy is already configured properly."),
        "{}",
        out.stderr
    );

    let name = bucket.clone();
    let delete = mock!(Client::delete_bucket_policy)
        .match_requests(move |request| request.bucket() == Some(name.as_str()))
        .then_output(|| DeleteBucketPolicyOutput::builder().build());
    let mut rules = vec![caller_identity(), delete.clone()];
    rules.extend(with_policy(Some(&own_only)));
    ok(&prj.cli(sdk(&s3, &cfn, &rules)), &DELETE).await;
    assert_eq!(delete.num_calls(), 1);
    assert!(!cfn.exists(&format!("prod-{project}-web-cloudfront")));
}

/// stack が deploy 済みになるまで、deploy 後の状態 (bucket policy) は書かない。
/// policy と account の rule を置いていないので、読もうとすれば落ちる
#[tokio::test(flavor = "multi_thread")]
async fn test_post_state_is_skipped_until_stack_is_deployed() {
    let project = "cfnostack";
    let prj = Project::new(&toml(project, CLOUDFRONT));
    let (s3, cfn) = (FakeS3::with_bucket(&bucket(project)), FakeCfn::new());
    ok(&prj.cli(sdk(&s3, &cfn, &[])), &POST).await;
    assert_eq!(s3.all_calls(), Vec::<String>::new());

    // template が変わった (hash が違う) stack も同じ
    cfn.put(
        &format!("prod-{project}-web-cloudfront"),
        "CREATE_COMPLETE",
        "0000000000000000",
        &[("DistributionId", DISTRIBUTION)],
    );
    ok(&prj.cli(sdk(&s3, &cfn, &[])), &POST).await;
    assert_eq!(s3.all_calls(), Vec::<String>::new());
}

// ---- cloudfront: upload ----

/// build の出力 (dist は build コマンドが作る) と upload_dir の中身
fn site(prj: &Project) {
    prj.write(
        "build.sh",
        "mkdir -p dist/js && cp src/index.html dist/ && cp src/app.js dist/js/ && pwd > built-in.txt\n",
    );
    prj.write("src/index.html", "<html>v1</html>");
    prj.write("src/app.js", "console.log(1)");
    prj.write("build/assets/a.css", "a{}");
    prj.write("build/assets/img/b.png", "png");
    prj.write("build/assetsx/x.txt", "x");
}

/// upload の準備: bucket・deploy 済みの stack・invalidation の受け口
struct Upload {
    prj: Project,
    bucket: String,
    s3: FakeS3,
    cfn: FakeCfn,
    invalidations: HttpRecorder,
}

impl Upload {
    async fn new(project: &str) -> Self {
        let prj = Project::new(&toml(project, CLOUDFRONT));
        let bucket = bucket(project);
        let (s3, cfn) = (FakeS3::with_bucket(&bucket), FakeCfn::new());
        place_cloudfront_stack(&prj, &cfn, project).await;
        Self {
            prj,
            bucket,
            s3,
            cfn,
            invalidations: HttpRecorder::start(201, "<Invalidation></Invalidation>"),
        }
    }

    fn cli(&self) -> crate::cli_env::CliEnv {
        let rules = self.cfn.rules();
        let mut all: Vec<&Rule> = rules.iter().collect();
        let s3_rules = self.s3.rules();
        all.extend(s3_rules.iter());
        self.prj.cli(mock_sdk_at(&all, &self.invalidations.url))
    }

    fn args<'a>(&self, part: &'a str, extra: &[&'a str]) -> Vec<&'a str> {
        let mut args = vec![part, "--stage", "prod", "--cloudfront", "web"];
        args.extend_from_slice(extra);
        args
    }

    /// 届いた invalidation の path の列 (request ごと)
    fn invalidated(&self) -> Vec<Vec<String>> {
        self.invalidations
            .requests()
            .iter()
            .map(|request| {
                assert_eq!(request.method, "POST");
                assert_eq!(
                    request.path,
                    format!("/2020-05-31/distribution/{DISTRIBUTION}/invalidation")
                );
                // CloudFront は global service で、署名の region は us-east-1
                let authorization = &request.headers["authorization"];
                assert!(
                    authorization.starts_with("AWS4-HMAC-SHA256 Credential=AKIDTEST/")
                        && authorization.contains("/us-east-1/cloudfront/aws4_request"),
                    "{authorization}"
                );
                let paths: Vec<String> = request
                    .body
                    .split("<Path>")
                    .skip(1)
                    .map(|part| part.split("</Path>").next().unwrap().to_string())
                    .collect();
                assert!(
                    request
                        .body
                        .contains(&format!("<Quantity>{}</Quantity>", paths.len())),
                    "{}",
                    request.body
                );
                paths
            })
            .collect()
    }

    fn object(&self, key: &str) -> crate::testing::s3::StoredObject {
        self.s3
            .object(&self.bucket, key)
            .unwrap_or_else(|| panic!("{key} が無い"))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_upload_writes_headers_and_skips_unchanged() {
    let up = Upload::new("cfup").await;
    site(&up.prj);
    // 隣の prefix (assetsx) と、route の外の object には触らない
    up.s3.put(&up.bucket, "other/keep.txt", b"keep");

    let out = ok(&up.cli(), &up.args("upload", &[])).await;
    // build は pocket.toml のディレクトリで実行される
    let built_in = std::fs::read_to_string(up.prj.root.join("built-in.txt")).unwrap();
    assert_eq!(built_in.trim(), up.prj.root.to_str().unwrap());
    assert_eq!(
        up.s3.keys(&up.bucket),
        set([
            "assets/a.css",
            "assets/img/b.png",
            "assetsx/x.txt",
            "other/keep.txt",
            "spa/index.html",
            "spa/js/app.js",
        ])
    );
    let headers = |key: &str| {
        let object = up.object(key);
        (object.content_type, object.cache_control)
    };
    let some = |text: &str| Some(text.to_string());
    assert_eq!(
        headers("spa/index.html"),
        (some("text/html"), some("no-cache, no-store"))
    );
    assert_eq!(headers("spa/js/app.js").1, some("max-age=31536000"));
    assert_eq!(
        headers("assets/a.css"),
        (some("text/css"), some("public, max-age=3600, immutable"))
    );
    assert_eq!(headers("assets/img/b.png").0, some("image/png"));
    assert_eq!(headers("assetsx/x.txt").1, None);
    // 本文はファイルの内容 (ETag = MD5 が一致すれば、次回は skip する)
    assert_eq!(up.object("spa/index.html").body, b"<html>v1</html>");
    assert_eq!(up.object("assets/a.css").body, b"a{}");
    assert_eq!(up.s3.body(&up.bucket, "other/keep.txt"), b"keep");
    // 変更があった 3 route を 1 回の invalidation にまとめる
    assert_eq!(up.invalidated(), [["/*", "/assets/*", "/assetsx/*"]]);
    assert!(
        out.stderr
            .contains("CloudFront キャッシュ無効化をリクエストしました: /*, /assets/*, /assetsx/*"),
        "{}",
        out.stderr
    );

    // 2 回目は何も上げず、invalidation も出さない
    up.s3.clear_calls();
    let out = ok(&up.cli(), &up.args("upload", &["--skip-build"])).await;
    assert_eq!(
        out.stderr
            .matches("0 ファイルをアップロードしました")
            .count(),
        3,
        "{}",
        out.stderr
    );
    assert_eq!(up.s3.writes(), Vec::<String>::new());
    assert_eq!(up.invalidated().len(), 1);
}

/// 同じ内容の object が先にあれば (Python 版 CLI が上げたものを含む) 上げ直さない。
/// ローカルから消えたファイルは、spa (delete_stale) では消し、content_hash では旧版を残す
#[tokio::test(flavor = "multi_thread")]
async fn test_upload_skips_existing_objects_and_handles_stale() {
    let up = Upload::new("cfuppy").await;
    site(&up.prj);
    let built = std::process::Command::new("sh")
        .arg("build.sh")
        .current_dir(&up.prj.root)
        .status()
        .unwrap();
    assert!(built.success());
    for (key, path) in [
        ("spa/index.html", "dist/index.html"),
        ("spa/js/app.js", "dist/js/app.js"),
        ("assets/a.css", "build/assets/a.css"),
        ("assets/img/b.png", "build/assets/img/b.png"),
        ("assetsx/x.txt", "build/assetsx/x.txt"),
    ] {
        let content = std::fs::read(up.prj.root.join(path)).unwrap();
        up.s3.put(&up.bucket, key, &content);
    }

    let out = ok(&up.cli(), &up.args("upload", &["--skip-build"])).await;
    assert_eq!(
        out.stderr
            .matches("0 ファイルをアップロードしました")
            .count(),
        3,
        "{}",
        out.stderr
    );
    assert_eq!(up.s3.writes(), Vec::<String>::new());
    assert_eq!(up.invalidated().len(), 0);

    std::fs::remove_file(up.prj.root.join("dist/js/app.js")).unwrap();
    std::fs::remove_file(up.prj.root.join("build/assets/a.css")).unwrap();
    let out = ok(&up.cli(), &up.args("upload", &["--skip-build"])).await;
    assert!(out.stderr.contains("削除 1、prefix: spa"), "{}", out.stderr);
    assert!(
        out.stderr.contains("旧版を保持 1、prefix: assets)"),
        "{}",
        out.stderr
    );
    assert_eq!(
        up.s3.writes(),
        [format!("DeleteObject {}/spa/js/app.js", up.bucket)]
    );
    assert!(up.s3.object(&up.bucket, "assets/a.css").is_some());
    // 削除だけでも、その route は invalidation する (残しただけの route はしない)
    assert_eq!(up.invalidated(), [["/*"]]);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_upload_stops_on_build_failure_and_missing_upload_dir() {
    let up = Upload::new("cfupng").await;
    up.s3.put(&up.bucket, "spa/old.html", b"old");

    // build の出力先が無い: prefix の object を消さずに止める
    fail(
        &up.cli(),
        &up.args("upload", &["--skip-build"]),
        "がありません",
    )
    .await;
    // build の失敗: 何も上げずに止める
    up.prj.write("build.sh", "exit 3\n");
    fail(
        &up.cli(),
        &up.args("upload", &[]),
        "build コマンドが失敗しました (exit 3): sh build.sh",
    )
    .await;
    assert_eq!(up.s3.keys(&up.bucket), set(["spa/old.html"]));
    assert_eq!(up.s3.writes(), Vec::<String>::new());
    assert_eq!(up.invalidated().len(), 0);
}

/// invalidation が拒否されたら、応答の内容を付けて失敗する
#[tokio::test(flavor = "multi_thread")]
async fn test_upload_fails_when_invalidation_is_rejected() {
    let mut up = Upload::new("cfupdeny").await;
    up.invalidations = HttpRecorder::start(403, "<Error><Code>AccessDenied</Code></Error>");
    site(&up.prj);
    let error = fail(
        &up.cli(),
        &up.args("upload", &[]),
        "cloudfront create_invalidation: 403",
    )
    .await;
    assert!(error.contains("AccessDenied"), "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_managed_assets_follow_stage_directory() {
    let up = Upload::new("cfma").await;
    let managed = || -> BTreeSet<String> {
        up.s3
            .keys(&up.bucket)
            .into_iter()
            .filter(|key| key.starts_with("pocket_managed/"))
            .collect()
    };

    // ディレクトリが無ければ警告だけ
    let out = ok(&up.cli(), &up.args("managed-assets", &[])).await;
    assert!(
        out.stderr
            .contains("managed_assets ディレクトリが見つかりません"),
        "{}",
        out.stderr
    );
    assert_eq!(up.s3.all_calls(), Vec::<String>::new());

    // default のディレクトリの直下のファイルだけを上げ、無いものは消す
    up.prj.write("fonts/default/a.woff2", "default");
    up.prj.write("fonts/default/sub/x", "no");
    up.s3
        .put(&up.bucket, "pocket_managed/stale.woff2", b"stale");
    ok(&up.cli(), &up.args("managed-assets", &[])).await;
    assert_eq!(managed(), set(["pocket_managed/a.woff2"]));
    let object = up.object("pocket_managed/a.woff2");
    assert_eq!(object.body, b"default");
    assert_eq!(object.content_type.as_deref(), Some("font/woff2"));

    // stage のディレクトリがあればそちらだけを使う
    up.prj.write("fonts/prod/b.woff2", "prod");
    ok(&up.cli(), &up.args("managed-assets", &[])).await;
    assert_eq!(managed(), set(["pocket_managed/b.woff2"]));
    // 2 回目も同じ結果
    ok(&up.cli(), &up.args("managed-assets", &[])).await;
    assert_eq!(managed(), set(["pocket_managed/b.woff2"]));
    assert_eq!(up.object("pocket_managed/b.woff2").body, b"prod");
    // invalidation は出さない
    assert_eq!(up.invalidated().len(), 0);
}
