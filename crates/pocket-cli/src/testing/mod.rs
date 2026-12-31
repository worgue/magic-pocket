//! テストの共有の補助: 応答を差し替えた [`Sdk`] と、それを持つ [`CliEnv`]。
//!
//! AWS の応答は `aws-smithy-mocks` の rule (`mock!`) で決める。rule に合わない request は
//! panic する (呼ぶはずのない API を呼んだら落ちる)。**書き込みの rule は、呼ばれた回数
//! (`rule.num_calls()`) と request の値 (`match_requests`) を必ず確かめる** (応答を登録した
//! だけで通るテストにしない)。
//!
//! テストコードから SDK の `.send()` を呼ばない (`tests/test_permissions_sync.py` が
//! `crates/pocket-cli/src` の `.send()` を走査して、CLI が呼ぶ API を割り出している)。
//! テストの準備は、rule の応答か fake の状態を直接置く。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use aws_config::{BehaviorVersion, Region, SdkConfig};
use aws_sdk_s3::config::{Credentials, SharedCredentialsProvider, SharedInterceptor};
use aws_smithy_mocks::{MockResponseInterceptor, Rule, RuleMode};

use crate::aws_util::Sdk;
use crate::cli_env::CliEnv;

pub mod cfn;
pub mod external;
pub mod http;
pub mod s3;
pub mod secrets;

/// テストの AWS の region (rule が region を見ないテストの既定)
pub const REGION: &str = "ap-northeast-1";

/// rule の応答を返す [`Sdk`]。rule は書いた順に試し、最初に合ったものを使う
/// (同じ rule を何度でも使う)
pub fn mock_sdk(rules: &[&Rule]) -> Sdk {
    mock_sdk_with(RuleMode::MatchAny, rules, None)
}

/// [`mock_sdk`] と同じ rule で、署名した HTTP で呼ぶ API の宛先を `endpoint`
/// ([`http::HttpRecorder`] の url) にした [`Sdk`]
pub fn mock_sdk_at(rules: &[&Rule], endpoint: &str) -> Sdk {
    mock_sdk_with(RuleMode::MatchAny, rules, Some(endpoint))
}

fn mock_sdk_with(mode: RuleMode, rules: &[&Rule], endpoint: Option<&str>) -> Sdk {
    let mut interceptor = MockResponseInterceptor::new().rule_mode(mode);
    for rule in rules {
        interceptor = interceptor.with_rule(rule);
    }
    let mut builder = SdkConfig::builder();
    if let Some(endpoint) = endpoint {
        builder = builder.endpoint_url(endpoint);
    }
    let config = builder
        .behavior_version(BehaviorVersion::latest())
        .region(Region::new(REGION))
        .credentials_provider(SharedCredentialsProvider::new(Credentials::new(
            "AKIDTEST", "secret", None, None, "test",
        )))
        .http_client(aws_smithy_mocks::create_mock_http_client())
        .build();
    Sdk::mocked(config, SharedInterceptor::new(interceptor))
}

/// SDK の本物の HTTP の経路で `endpoint` ([`http::HttpRecorder`] の url) を呼ぶ [`Sdk`]
/// (rule を載せない)。
///
/// rule の応答は SDK の型を組み立てて返すので、応答の本文の読み取りを通らない。本文の読み方を
/// 確かめるテストに使う
pub fn http_sdk(endpoint: &str) -> Sdk {
    let config = SdkConfig::builder()
        .behavior_version(BehaviorVersion::latest())
        .region(Region::new(REGION))
        .credentials_provider(SharedCredentialsProvider::new(Credentials::new(
            "AKIDTEST", "secret", None, None, "test",
        )))
        .endpoint_url(endpoint)
        .build();
    Sdk::from_config(config, false)
}

/// `cwd` で実行した、環境変数 `vars` の [`CliEnv`]
pub fn cli_env(cwd: &Path, vars: &[(&str, &str)], sdk: Sdk) -> CliEnv {
    let vars: BTreeMap<String, String> = vars
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect();
    CliEnv::new(cwd.to_path_buf(), vars, sdk)
}

/// pocket.toml を持つ一時の project dir
pub struct Project {
    _dir: tempfile::TempDir,
    /// pocket.toml のある dir (symlink を解いた path)
    pub root: PathBuf,
}

impl Project {
    pub fn new(toml: &str) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("canonicalize").join("prj");
        std::fs::create_dir(&root).expect("mkdir");
        let project = Self { _dir: dir, root };
        project.write("pocket.toml", toml);
        project.write("pyproject.toml", "[project]\nname = \"e2e-prj\"\n");
        project
    }

    /// project dir からの相対 path にファイルを書く (親 dir は作る)
    pub fn write(&self, relative: &str, text: &str) {
        let path = self.root.join(relative);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, text).expect("write");
    }

    /// project dir で実行した [`CliEnv`] (環境変数なし)
    pub fn cli(&self, sdk: Sdk) -> CliEnv {
        cli_env(&self.root, &[], sdk)
    }
}

/// status の「宣言から消えた resource が残っていないか」の検査が読む応答
/// (RDS の cluster は無い・Backup の plan は無い)
pub fn no_orphans() -> Vec<Rule> {
    use aws_sdk_backup::operation::list_backup_plans::ListBackupPlansOutput;
    use aws_sdk_rds::operation::describe_db_clusters::DescribeDBClustersError;
    use aws_sdk_rds::types::error::DbClusterNotFoundFault;
    use aws_smithy_mocks::mock;

    let cluster = mock!(aws_sdk_rds::Client::describe_db_clusters).then_error(|| {
        let meta = aws_sdk_rds::error::ErrorMetadata::builder()
            .code("DBClusterNotFoundFault")
            .message("DBCluster not found")
            .build();
        DescribeDBClustersError::DbClusterNotFoundFault(
            DbClusterNotFoundFault::builder().meta(meta).build(),
        )
    });
    let plans = mock!(aws_sdk_backup::Client::list_backup_plans)
        .then_output(|| ListBackupPlansOutput::builder().build());
    vec![cluster, plans]
}
