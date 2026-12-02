//! コマンドの外から入るもの (作業ディレクトリ・環境変数・AWS の設定) を 1 つにまとめる。
//!
//! 入口の関数は [`CliEnv`] を引数で受け取り、プロセスの cwd・環境変数・AWS の設定を自分では
//! 読まない (テストは、一時ディレクトリと応答を差し替えた [`Sdk`] を持つ `CliEnv` を渡す)。
//! 利用者への確認の入力 (stdin) もここから読む ([`CliEnv::read_line`])。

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
    /// 確認への入力の行 (テスト用。端末の stdin の代わり)
    #[cfg(test)]
    stdin: std::sync::Mutex<std::collections::VecDeque<String>>,
    /// 確認で出した文言 (テスト用)
    #[cfg(test)]
    asked: std::sync::Mutex<Vec<String>>,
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
            #[cfg(test)]
            stdin: Default::default(),
            #[cfg(test)]
            asked: Default::default(),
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
            stdin: Default::default(),
            asked: Default::default(),
        }
    }

    /// 確認への入力を、行ごとに並べる (テスト用。尽きたら「入力が閉じている」になる)
    #[cfg(test)]
    pub fn type_lines(&self, lines: &[&str]) {
        let mut stdin = self.stdin.lock().expect("stdin");
        stdin.extend(lines.iter().map(|line| format!("{line}\n")));
    }

    /// 確認で出した文言 (テスト用。聞いた順)
    #[cfg(test)]
    pub fn asked(&self) -> Vec<String> {
        self.asked.lock().expect("asked").clone()
    }

    /// `prompt` を出して、利用者の入力を 1 行読む。入力が閉じていれば `None`
    pub fn read_line(&self, prompt: &str) -> std::io::Result<Option<String>> {
        #[cfg(not(test))]
        {
            use std::io::{BufRead as _, Write as _};

            print!("{prompt}");
            std::io::stdout().flush()?;
            let mut line = String::new();
            let read = std::io::stdin().lock().read_line(&mut line)?;
            Ok((read > 0).then_some(line))
        }
        #[cfg(test)]
        {
            self.asked.lock().expect("asked").push(prompt.to_string());
            Ok(self.stdin.lock().expect("stdin").pop_front())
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

    /// カスタム endpoint (`AWS_ENDPOINT_URL`。S3 互換の storage 等) が指定されているか
    fn custom_s3_endpoint(&self) -> bool {
        ["AWS_ENDPOINT_URL_S3", "AWS_ENDPOINT_URL"]
            .iter()
            .any(|name| self.var(name).is_some_and(|value| !value.is_empty()))
    }
}
