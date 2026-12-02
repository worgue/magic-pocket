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
use std::path::Path;

use aws_config::{BehaviorVersion, Region, SdkConfig};
use aws_sdk_s3::config::{Credentials, SharedCredentialsProvider, SharedInterceptor};
use aws_smithy_mocks::{MockResponseInterceptor, Rule, RuleMode};

use crate::aws_util::Sdk;
use crate::cli_env::CliEnv;

pub mod s3;

/// テストの AWS の region (rule が region を見ないテストの既定)
pub const REGION: &str = "ap-northeast-1";

/// rule の応答を返す [`Sdk`]。rule は書いた順に試し、最初に合ったものを使う
/// (同じ rule を何度でも使う)
pub fn mock_sdk(rules: &[&Rule]) -> Sdk {
    mock_sdk_with(RuleMode::MatchAny, rules)
}

fn mock_sdk_with(mode: RuleMode, rules: &[&Rule]) -> Sdk {
    let mut interceptor = MockResponseInterceptor::new().rule_mode(mode);
    for rule in rules {
        interceptor = interceptor.with_rule(rule);
    }
    let config = SdkConfig::builder()
        .behavior_version(BehaviorVersion::latest())
        .region(Region::new(REGION))
        .credentials_provider(SharedCredentialsProvider::new(Credentials::new(
            "AKIDTEST", "secret", None, None, "test",
        )))
        .http_client(aws_smithy_mocks::create_mock_http_client())
        .build();
    Sdk::mocked(config, SharedInterceptor::new(interceptor))
}

/// `cwd` で実行した、環境変数 `vars` の [`CliEnv`]
pub fn cli_env(cwd: &Path, vars: &[(&str, &str)], sdk: Sdk) -> CliEnv {
    let vars: BTreeMap<String, String> = vars
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect();
    CliEnv::new(cwd.to_path_buf(), vars, sdk)
}
