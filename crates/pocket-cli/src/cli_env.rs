//! コマンドの外から入るもの (作業ディレクトリ・環境変数・AWS の設定) を 1 つにまとめる。
//!
//! 入口の関数は [`CliEnv`] を引数で受け取り、プロセスの cwd・環境変数・AWS の設定を自分では
//! 読まない (テストは、一時ディレクトリと応答を差し替えた [`Sdk`] を持つ `CliEnv` を渡す)。
//! 子プロセスへ渡す環境と作業ディレクトリは、ここを通さない (プロセスの環境をそのまま継ぐ)。

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Context as _, Result};
use tokio::sync::OnceCell;

use crate::aws_util::Sdk;

pub struct CliEnv {
    /// コマンドを実行したディレクトリ (pocket.toml を探す起点・相対 path の基準)
    pub cwd: PathBuf,
    vars: BTreeMap<String, String>,
    sdk: OnceCell<Sdk>,
    static_sdk: OnceCell<Sdk>,
}

impl CliEnv {
    /// プロセスの cwd と環境変数から作る。AWS の設定は読まない ([`CliEnv::sdk`] が最初に
    /// 呼ばれたときに読む。`version`・引数の誤り・`settings` は AWS の設定を読まずに終わる)
    pub fn from_process() -> Result<Self> {
        let cwd = std::env::current_dir().context("作業ディレクトリを取得できません")?;
        // UTF-8 でない環境変数は読まない (`std::env::var` が Err を返すのと同じ扱い)
        let vars = std::env::vars_os()
            .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
            .collect();
        Ok(Self {
            cwd,
            vars,
            sdk: OnceCell::new(),
            static_sdk: OnceCell::new(),
        })
    }

    /// 作業ディレクトリ・環境変数・AWS の設定を直接与える (テスト用)
    #[cfg(test)]
    pub fn new(cwd: PathBuf, vars: BTreeMap<String, String>, sdk: Sdk) -> Self {
        Self {
            cwd,
            vars,
            sdk: OnceCell::new_with(Some(sdk.clone())),
            static_sdk: OnceCell::new_with(Some(sdk)),
        }
    }

    /// 環境変数 (未設定は None)
    pub fn var(&self, name: &str) -> Option<&str> {
        self.vars.get(name).map(String::as_str)
    }

    /// 環境変数の全部 (Context の入力)
    pub fn vars(&self) -> &BTreeMap<String, String> {
        &self.vars
    }

    /// AWS の設定。最初の 1 回だけ環境から読む
    pub async fn sdk(&self) -> &Sdk {
        self.sdk
            .get_or_init(|| Sdk::load(self.custom_s3_endpoint()))
            .await
    }

    /// static 系 (`pocket static …`) の AWS の設定 ([`Sdk::load_for_static`])。
    /// 最初の 1 回だけ読む (1 回のコマンドが使う region は pocket.toml の 1 つ)
    pub async fn static_sdk(&self, region: &str) -> &Sdk {
        self.static_sdk
            .get_or_init(|| Sdk::load_for_static(region, self.custom_s3_endpoint()))
            .await
    }

    /// static 系の設定で作る、`region` の S3 の client
    pub async fn static_s3(&self, region: &str) -> aws_sdk_s3::Client {
        self.static_sdk(region).await.s3_client(region)
    }

    /// moto 等のカスタム endpoint (`AWS_ENDPOINT_URL`) が指定されているか
    fn custom_s3_endpoint(&self) -> bool {
        ["AWS_ENDPOINT_URL_S3", "AWS_ENDPOINT_URL"]
            .iter()
            .any(|name| self.var(name).is_some_and(|value| !value.is_empty()))
    }
}
