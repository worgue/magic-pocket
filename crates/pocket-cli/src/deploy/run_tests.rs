//! `pocket deploy` / `destroy` を、S3 だけの最小の stage で入口から通すテスト。
//!
//! パイプライン全体 (state bucket の確保 → 状態の判定 → 作成 → state の記録 → 削除) と、
//! Python 版 CLI (0.49 まで) が deploy した stage (同じ state・同じ bucket) を引き継げることを
//! 見る。リソースごとの書き込みは部品のテスト (`parts::tests`)、手順の順と分岐は
//! `pipeline` / `destroy` のテスト (fake) が持つ

use std::collections::BTreeSet;

use aws_sdk_sts::operation::get_caller_identity::GetCallerIdentityOutput;
use aws_smithy_mocks::{mock, Rule};
use serde_json::{json, Value};

use super::destroy_run::{self, DestroyArgs};
use super::run::{self, DeployArgs};
use crate::cli_env::CliEnv;
use crate::status::sink::Recorded;
use crate::testing::cfn::FakeCfn;
use crate::testing::s3::{all_blocked, put_all_blocked, BucketSettings, FakeS3};
use crate::testing::{no_orphans, Project};

const REGION: &str = "ap-southeast-1";
const STATE_KEY: &str = "resources.json";

/// S3 だけの stage の project と、その AWS
struct Stage {
    prj: Project,
    s3: FakeS3,
    bucket: String,
    state_bucket: String,
}

/// bucket の設定の今の値
#[derive(Clone, Copy)]
enum Settings {
    /// 何も設定していない (作った直後の bucket)
    None,
    /// pocket が `[s3]` だけの宣言から作った bucket (public access block だけ)
    Private,
}

impl Stage {
    fn new(project: &str) -> Self {
        let toml = format!(
            "[general]\nregion = \"{REGION}\"\nproject_name = \"{project}\"\nstages = [\"prod\"]\n\n[s3]\n"
        );
        Self {
            prj: Project::new(&toml),
            s3: FakeS3::new(),
            bucket: format!("prod-{project}-pocket"),
            state_bucket: format!("prod-{project}-pocket-state"),
        }
    }

    /// `settings` の bucket を相手にする [`CliEnv`]。`extra` は書き込みの rule
    fn cli(&self, settings: Settings, extra: &[Rule]) -> CliEnv {
        let identity = mock!(aws_sdk_sts::Client::get_caller_identity).then_output(|| {
            GetCallerIdentityOutput::builder()
                .account("123456789012")
                .build()
        });
        let current = match settings {
            Settings::None => BucketSettings::default(),
            Settings::Private => BucketSettings {
                public_access_block: Some(all_blocked()),
                ..BucketSettings::default()
            },
        };
        let mut rules = extra.to_vec();
        rules.push(identity);
        rules.extend(current.get_rules());
        rules.extend(FakeCfn::new().rules());
        rules.extend(no_orphans());
        self.prj
            .cli(self.s3.sdk_with(&rules.iter().collect::<Vec<_>>()))
    }

    fn buckets(&self) -> BTreeSet<String> {
        self.s3.buckets()
    }

    fn state_text(&self) -> String {
        String::from_utf8(self.s3.body(&self.state_bucket, STATE_KEY)).unwrap()
    }

    fn state(&self) -> Value {
        serde_json::from_str(&self.state_text()).unwrap()
    }
}

async fn deploy(cli: &CliEnv) -> Result<String, String> {
    let args = DeployArgs {
        stage: "prod".to_string(),
        promote: None,
        openpath: None,
        skip_frontend: false,
        yes: false,
    };
    let mut sink = Recorded::default();
    match run::run(cli, args, &mut sink).await {
        Ok(()) => Ok(sink.stderr()),
        Err(e) => Err(format!("{e:#}\n{}", sink.stderr())),
    }
}

async fn destroy(cli: &CliEnv, yes: bool, with_state_bucket: bool) -> Result<String, String> {
    let args = DestroyArgs {
        stage: "prod".to_string(),
        without_secrets: false,
        with_state_bucket,
        yes,
    };
    let mut sink = Recorded::default();
    match destroy_run::run(cli, args, &mut sink).await {
        Ok(()) => Ok(sink.stderr()),
        Err(e) => Err(format!("{e:#}\n{}", sink.stderr())),
    }
}

fn set<const N: usize>(names: [&str; N]) -> BTreeSet<String> {
    names.iter().map(|name| name.to_string()).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn test_deploy_destroy_redeploy() {
    let stage = Stage::new("dplcycle");
    let (bucket, state_bucket) = (stage.bucket.as_str(), stage.state_bucket.as_str());

    // 何も無い所への deploy: state bucket → bucket の順に作り、どちらも public access をふさぐ
    let (put_block, blocked) = put_all_blocked();
    let out = deploy(&stage.cli(Settings::None, &[put_block]))
        .await
        .unwrap();
    assert!(out.contains("Creating S3..."), "{out}");
    assert_eq!(*blocked.lock().unwrap(), [state_bucket, bucket]);
    assert_eq!(
        stage.s3.writes(),
        [
            format!("CreateBucket {state_bucket} [{REGION}]"),
            format!("CreateBucket {bucket} [{REGION}]"),
            format!("PutObject {state_bucket}/{STATE_KEY}"),
        ]
    );
    let expected = json!({"version": 1, "resources": {"s3": {"bucket_name": bucket}}});
    assert_eq!(stage.state(), expected);
    let object = stage.s3.object(state_bucket, STATE_KEY).unwrap();
    assert_eq!(object.content_type.as_deref(), Some("application/json"));

    // 2 回目は何も書かない (bucket の設定の書き込みの rule を置いていない。state も内容が同じなので書かない)
    stage.s3.clear_calls();
    let out = deploy(&stage.cli(Settings::Private, &[])).await.unwrap();
    assert!(out.contains("S3 is already the latest version."), "{out}");
    assert!(!out.contains("Creating"), "{out}");
    assert_eq!(stage.s3.writes(), Vec::<String>::new());
    assert_eq!(stage.state(), expected);

    // 確認に答えられない (入力が閉じている) ときは消さない
    stage.s3.clear_calls();
    let cli = stage.cli(Settings::Private, &[]);
    let error = destroy(&cli, false, false).await.unwrap_err();
    assert!(error.contains("Aborted!"), "{error}");
    assert!(
        error.contains(&format!("  - S3 バケット: {bucket}")),
        "{error}"
    );
    assert_eq!(cli.asked().len(), 1, "{:?}", cli.asked());
    assert_eq!(stage.s3.writes(), Vec::<String>::new());
    // 断ったときも同じ
    let cli = stage.cli(Settings::Private, &[]);
    cli.type_lines(&["n"]);
    let error = destroy(&cli, false, false).await.unwrap_err();
    assert!(error.contains("Aborted!"), "{error}");
    assert_eq!(stage.buckets(), set([bucket, state_bucket]));

    // -y は聞かずに消す。state bucket は --with-state-bucket を付けたときだけ消す
    let cli = stage.cli(Settings::Private, &[]);
    let out = destroy(&cli, true, false).await.unwrap();
    assert!(
        out.contains("stage 'prod' の全リソースを削除しました。"),
        "{out}"
    );
    assert_eq!(cli.asked(), Vec::<String>::new());
    assert_eq!(stage.buckets(), set([state_bucket]));
    let out = destroy(&stage.cli(Settings::None, &[]), true, false)
        .await
        .unwrap();
    assert!(
        out.contains("削除対象のリソースが見つかりません。"),
        "{out}"
    );

    // 消した後にもう一度 deploy できる
    let (put_block, blocked) = put_all_blocked();
    let out = deploy(&stage.cli(Settings::None, &[put_block]))
        .await
        .unwrap();
    assert!(out.contains("Creating S3..."), "{out}");
    assert_eq!(*blocked.lock().unwrap(), [bucket]);
    assert_eq!(stage.buckets(), set([bucket, state_bucket]));
    let out = destroy(&stage.cli(Settings::Private, &[]), true, true)
        .await
        .unwrap();
    assert!(out.contains("  - ステートバケット"), "{out}");
    assert_eq!(stage.buckets(), set([]));
}

/// Python 版が deploy した stage を引き継ぐ: 何も作り直さず、Python 版が書いた別の記録を消さない
#[tokio::test(flavor = "multi_thread")]
async fn test_stage_deployed_by_python_is_taken_over() {
    let stage = Stage::new("dplstate");
    let (bucket, state_bucket) = (stage.bucket.as_str(), stage.state_bucket.as_str());
    // Python 版の state の書き方 (json.dumps(state, indent=2))
    let by_python = format!(
        "{{\n  \"version\": 1,\n  \"resources\": {{\n    \"s3\": {{\n      \"bucket_name\": \"{bucket}\"\n    }}\n  }}\n}}"
    );
    stage.s3.create_bucket(state_bucket);
    stage.s3.create_bucket(bucket);
    stage.s3.put(state_bucket, STATE_KEY, by_python.as_bytes());

    let out = deploy(&stage.cli(Settings::Private, &[])).await.unwrap();
    assert!(out.contains("S3 is already the latest version."), "{out}");
    assert_eq!(stage.state_text(), by_python);
    assert_eq!(stage.buckets(), set([bucket, state_bucket]));

    // 種別ごとに merge する (upstash の記録は Rust の CLI が書かないもの)
    let with_other = json!({
        "version": 1,
        "resources": {
            "s3": {"bucket_name": bucket},
            "upstash": {"database_name": "kept"},
        },
    });
    stage
        .s3
        .put(state_bucket, STATE_KEY, with_other.to_string().as_bytes());
    destroy(&stage.cli(Settings::Private, &[]), true, false)
        .await
        .unwrap();
    let (put_block, _) = put_all_blocked();
    deploy(&stage.cli(Settings::None, &[put_block]))
        .await
        .unwrap();
    assert_eq!(stage.state(), with_other);
    // Rust が書いた state のテキストは Python 版の書き方 (indent=2) と同じ
    assert_eq!(
        stage.state_text(),
        format!(
            "{{\n  \"version\": 1,\n  \"resources\": {{\n    \"s3\": {{\n      \"bucket_name\": \"{bucket}\"\n    }},\n    \"upstash\": {{\n      \"database_name\": \"kept\"\n    }}\n  }}\n}}"
        )
    );
}

/// 壊れた state を空として扱わない (残存リソースの検出が効かなくなる)
#[tokio::test(flavor = "multi_thread")]
async fn test_broken_state_stops_deploy() {
    let stage = Stage::new("dplbroken");
    stage.s3.create_bucket(&stage.state_bucket);
    stage.s3.create_bucket(&stage.bucket);
    stage.s3.put(&stage.state_bucket, STATE_KEY, b"{broken");
    stage.s3.clear_calls();
    let error = deploy(&stage.cli(Settings::Private, &[]))
        .await
        .unwrap_err();
    assert!(
        error.contains("resources.json が JSON ではありません"),
        "{error}"
    );
    assert_eq!(stage.state_text(), "{broken");
    assert_eq!(stage.s3.writes(), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn test_promote_requires_container() {
    let stage = Stage::new("dplpromote");
    let args = DeployArgs {
        stage: "prod".to_string(),
        promote: Some("abc1234".to_string()),
        openpath: None,
        skip_frontend: false,
        yes: false,
    };
    let cli = stage.cli(Settings::None, &[]);
    let error = run::run(&cli, args, &mut Recorded::default())
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "container がこの stage に設定されていません。"
    );
    assert_eq!(stage.buckets(), set([]));
    assert_eq!(stage.s3.all_calls(), Vec::<String>::new());
}
