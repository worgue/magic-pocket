//! `pocket deploy-parts <部品>` を、一時の project dir と差し替えた AWS の応答に対して
//! 入口 ([`run`]) から通すテスト (部品ごとの AWS の読み書き)。

use clap::Parser;

use super::*;
use crate::status::sink::Recorded;

mod container;
mod db;
mod inbound;
mod s3_cloudfront;

#[derive(Parser)]
#[command(name = "deploy-parts")]
struct Args {
    #[command(subcommand)]
    part: DeployPart,
}

/// 1 回の実行の出力
#[derive(Debug)]
pub struct Out {
    pub stdout: String,
    pub stderr: String,
}

/// `pocket deploy-parts <args>` を実行する。失敗は、エラー文 (`{e:#}`) にそれまでの stderr を
/// 足した文字列で返す
pub async fn run_part(cli: &CliEnv, args: &[&str]) -> Result<Out, String> {
    let argv = std::iter::once("deploy-parts").chain(args.iter().copied());
    let parsed = Args::try_parse_from(argv).map_err(|e| e.to_string())?;
    let mut sink = Recorded::default();
    // 入口の future は大きい (全部品の分岐を持つ)。テストの thread の stack (2MB) に載せず heap に置く
    let result = Box::pin(run(cli, parsed.part, &mut sink)).await;
    let out = Out {
        stdout: sink.stdout(),
        stderr: sink.stderr(),
    };
    match result {
        Ok(()) => Ok(out),
        Err(e) => Err(format!("Error: {e:#}\n{}", out.stderr)),
    }
}

pub async fn ok(cli: &CliEnv, args: &[&str]) -> Out {
    match run_part(cli, args).await {
        Ok(out) => out,
        Err(error) => panic!("{args:?} が失敗した:\n{error}"),
    }
}

/// 失敗し、エラーの出力が `needle` を含むことを確かめる
pub async fn fail(cli: &CliEnv, args: &[&str], needle: &str) -> String {
    match run_part(cli, args).await {
        Ok(out) => panic!("{args:?} が成功した:\n{}", out.stderr),
        Err(error) => {
            assert!(error.contains(needle), "{needle:?} が無い:\n{error}");
            error
        }
    }
}

/// `pocket status --stage <stage>` の、`label` の行の状態 (`S3 status: COMPLETED` の `COMPLETED`)
pub async fn status_of(cli: &CliEnv, stage: &str, label: &str) -> String {
    let mut sink = Recorded::default();
    crate::status::run(cli, stage, false, &mut sink)
        .await
        .unwrap_or_else(|e| panic!("status が失敗した: {e:#}"));
    let prefix = format!("{label} status: ");
    let stderr = sink.stderr();
    let line = stderr
        .lines()
        .find(|line| line.starts_with(&prefix))
        .unwrap_or_else(|| panic!("{prefix} の行が無い:\n{stderr}"));
    line[prefix.len()..].to_string()
}
