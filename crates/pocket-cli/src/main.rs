//! `pocket`: magic-pocket の CLI。
//!
//! サブコマンド・引数・出力は Python 版 CLI (PyPI の magic-pocket-cli、0.49 系で廃止) を
//! 引き継いでいる。この crate のコメントの「Python 版」はそれを指す。

mod aws_util;
mod backup_cleanup;
mod cli_env;
mod context;
mod deploy;
mod django;
mod ec2;
mod image_build;
mod mapfile;
mod permissions;
mod publisher;
mod release;
mod resource;
mod sources;
mod stack;
mod static_cli;
mod status;
#[cfg(test)]
mod testing;
mod waf;

use std::io::{self, BufRead, Write};

use anyhow::Result;
use clap::{Parser, Subcommand};

use crate::cli_env::CliEnv;

#[derive(Parser)]
#[command(name = "pocket", version, about = "magic-pocket の CLI")]
struct Cli {
    #[command(subcommand)]
    command: Top,
}

#[derive(Subcommand)]
enum Top {
    /// 内容 hash の immutable key で配信する静的ファイル (object_hash) の操作
    Static {
        #[command(subcommand)]
        command: static_cli::StaticCommand,
    },
    /// Settings を JSON で出力する (pocket.toml のみ、AWS 不要)。secret はマスク
    Settings {
        /// stage 名
        #[arg(long, env = "POCKET_DEPLOY_STAGE")]
        stage: String,
    },
    /// Context を JSON で出力する (AWS API 呼び出しを伴う)。secret はマスク
    Context {
        /// stage 名
        #[arg(long, env = "POCKET_DEPLOY_STAGE")]
        stage: String,
    },
    /// deploy が管理する resource の状態を一覧で出す (AWS に何も書かない)
    Status {
        /// stage 名
        #[arg(long, env = "POCKET_DEPLOY_STAGE")]
        stage: String,
        /// 各 resource の説明と Context の JSON (secret はマスク) も出す
        #[arg(long)]
        show_info: bool,
    },
    /// 版を 1 行で出力する (`--version` と違い、版の番号だけを出す)
    Version,
    /// 作業ツリーを build し、git commit hash を tag にして ECR へ push する (deploy はしない)
    ///
    /// tag は COMMIT_HASH 環境変数があればそれを、無ければ `git rev-parse HEAD` を使う。
    /// commit hash と image 内容の一致が前提のため、working tree が dirty ならエラーで止まる
    Build {
        /// stage 名
        #[arg(long, env = "POCKET_DEPLOY_STAGE")]
        stage: String,
        /// working tree が dirty でも build する (ローカル検証用)
        #[arg(long)]
        allow_dirty: bool,
    },
    /// stage を deploy する (image の build → リソースの作成・更新 → 静的ファイルの upload)
    Deploy {
        /// stage 名
        #[arg(long, env = "POCKET_DEPLOY_STAGE")]
        stage: String,
        /// deploy の後に、URL のこの path をブラウザで開く
        #[arg(long)]
        openpath: Option<String>,
        /// route の upload をしない
        #[arg(long)]
        skip_frontend: bool,
        /// 確認プロンプトを自動で承認する
        #[arg(long, short = 'y')]
        yes: bool,
    },
    /// build 済みの `:<commit-hash>` image へ stage を向けて deploy する (再 build しない)
    ///
    /// `pocket build` で push した image に `:<stage>` の tag を移し、リソースと Lambda を
    /// 更新する
    Promote {
        /// stage 名
        #[arg(long, env = "POCKET_DEPLOY_STAGE")]
        stage: String,
        /// 昇格する image の git commit hash
        #[arg(long)]
        commit_hash: String,
        /// deploy の後に、URL のこの path をブラウザで開く
        #[arg(long)]
        openpath: Option<String>,
        /// route の upload をしない
        #[arg(long)]
        skip_frontend: bool,
        /// 確認プロンプトを自動で承認する
        #[arg(long, short = 'y')]
        yes: bool,
    },
    /// stage の全リソースを一括で削除する (削除対象を一覧で示し、確認してから消す)
    Destroy {
        /// stage 名
        #[arg(long, env = "POCKET_DEPLOY_STAGE")]
        stage: String,
        /// シークレットを削除せずに残す
        #[arg(long)]
        without_secrets: bool,
        /// state bucket も削除する
        #[arg(long)]
        with_state_bucket: bool,
        /// 確認プロンプトを自動で承認する (backup のデータは `-y` では削除しない)
        #[arg(long, short = 'y')]
        yes: bool,
    },
    /// AWS Backup のバックアップデータの操作
    Backup {
        #[command(subcommand)]
        command: backup_cleanup::BackupCommand,
    },
    /// 旧バージョンが残した account 共有リソースを削除する。
    ///
    /// 対象は 0.36 以前の backup vault (pocket-backup) とサービスロール
    /// (forge-pocket-backup-role)。AWS account を共有している全 stage・全 project を
    /// 0.37.0 以上で deploy し終えてから、account/region ごとに 1 回実行する
    /// (--stage は region の解決に使う)。旧リソースをまだ参照している plan /
    /// selection があれば中止する。IAM ロールは全 region 共通なので、複数 region で
    /// pocket を使っている場合は全 region の更新後に実行すること。
    CleanupDeprecated {
        /// stage 名
        #[arg(long, env = "POCKET_DEPLOY_STAGE")]
        stage: String,
        /// 旧 vault に残るバックアップデータ (recovery point) も削除する
        /// (account 内の他 project の分も含む)
        #[arg(long)]
        delete_recovery_points: bool,
        /// 対象の表示だけ行う
        #[arg(long)]
        dry_run: bool,
        /// 確認プロンプトをスキップ
        #[arg(long, short = 'y')]
        yes: bool,
    },
    /// 移行用 (将来の版で消す): 既存の stage の CloudFront に origin verify の secret header を付ける。
    ///
    /// この版から、CloudFront の lambda route に載せた handler は CloudFront 経由の request
    /// だけを受ける。lambda route を持つ CloudFront を前の版で deploy 済みの stage は、版を
    /// 上げたら (pocket.toml を変える前に) stage ごとに 1 回これを実行し、続けて
    /// `pocket deploy` を実行する。secret が無ければ作り、該当する CloudFront の stack だけを
    /// 更新する。移行が済んだ stage では何も書かない (何度実行してもよい)
    MigrateOriginVerify {
        /// stage 名
        #[arg(long, env = "POCKET_DEPLOY_STAGE")]
        stage: String,
    },
    /// resource 単位の操作 (状態・template・接続情報の表示など)
    Resource {
        #[command(subcommand)]
        command: resource::ResourceCommand,
    },
    /// Django の運用 (雛形の生成・deploy・静的ファイルの upload・management command の実行・
    /// DB のリセット)
    Django {
        #[command(subcommand)]
        command: django::DjangoCommand,
    },
    /// IAM 権限関連 (deploy に要る Action・pocket が使う role の定義と名前)
    Permissions {
        #[command(subcommand)]
        command: permissions::PermissionsCommand,
    },
    /// CloudFront の WAF の運用 (IP allowlist・rate limit)
    Waf {
        #[command(subcommand)]
        command: waf::WafCommand,
    },
    /// deploy の部品を 1 つずつ実行する (部品のテストと同じ入口。非表示)
    #[command(hide = true)]
    DeployParts {
        #[command(subcommand)]
        part: deploy::parts::DeployPart,
    },
}

/// `pocket settings`: runtime の `pocket.settings` と同じ JSON (マスク済み、indent 2)
fn print_settings(cli: &CliEnv, stage: &str) -> Result<()> {
    let toml_path = context::find_toml_path(cli)?;
    let (settings, advisories) =
        magic_pocket_settings::Settings::load_in(&toml_path, stage, &cli.cwd)?;
    for advisory in advisories {
        eprintln!("{}", advisory.message);
    }
    let masked = magic_pocket_settings::mask_secret_values(&settings.to_json());
    println!("{}", magic_pocket_settings::pyjson::dumps_indent2(&masked));
    Ok(())
}

async fn run(cli: &CliEnv, args: Cli) -> Result<()> {
    let sink: &mut dyn status::sink::Sink = &mut status::sink::Terminal::new();
    match args.command {
        Top::Static { command } => static_cli::run(cli, command, sink, &confirm).await,
        Top::Settings { stage } => print_settings(cli, &stage),
        Top::Context { stage } => context::print_context(cli, &stage, sink).await,
        Top::Status { stage, show_info } => status::run(cli, &stage, show_info, sink).await,
        Top::Build { stage, allow_dirty } => image_build::run_build(cli, &stage, allow_dirty).await,
        Top::Deploy {
            stage,
            openpath,
            skip_frontend,
            yes,
        } => {
            deploy::run::run(
                cli,
                deploy::run::DeployArgs {
                    stage,
                    promote: None,
                    openpath,
                    skip_frontend,
                    yes,
                },
                sink,
            )
            .await
        }
        Top::Promote {
            stage,
            commit_hash,
            openpath,
            skip_frontend,
            yes,
        } => {
            deploy::run::run(
                cli,
                deploy::run::DeployArgs {
                    stage,
                    promote: Some(commit_hash),
                    openpath,
                    skip_frontend,
                    yes,
                },
                sink,
            )
            .await
        }
        Top::Destroy {
            stage,
            without_secrets,
            with_state_bucket,
            yes,
        } => {
            deploy::destroy_run::run(
                cli,
                deploy::destroy_run::DestroyArgs {
                    stage,
                    without_secrets,
                    with_state_bucket,
                    yes,
                },
                sink,
            )
            .await
        }
        Top::MigrateOriginVerify { stage } => {
            deploy::origin_verify_migration::run(cli, &stage, sink).await
        }
        Top::Resource { command } => resource::run(cli, command, sink).await,
        Top::Waf { command } => waf::run(cli, command).await,
        Top::Permissions { command } => permissions::run(cli, command).await,
        Top::Django { command } => django::run(cli, command, sink).await,
        Top::Backup { command } => backup_cleanup::run_backup(cli, command, sink).await,
        Top::CleanupDeprecated {
            stage,
            delete_recovery_points,
            dry_run,
            yes,
        } => {
            backup_cleanup::run_cleanup_deprecated(
                cli,
                &stage,
                delete_recovery_points,
                dry_run,
                yes,
                sink,
            )
            .await
        }
        Top::DeployParts { part } => deploy::parts::run(cli, part, sink).await,
        Top::Version => {
            println!("{}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
    }
}

/// click.confirm 相当 (`[y/N]`。stdin が閉じていれば No)
fn confirm(prompt: &str) -> Result<bool> {
    print!("{prompt} [y/N]: ");
    io::stdout().flush()?;
    read_answer(&mut io::stdin().lock())
}

/// 確認への答えを 1 行読む (`y` / `yes` だけが Yes。大文字小文字は問わない)
fn read_answer(input: &mut dyn BufRead) -> Result<bool> {
    let mut line = String::new();
    input.read_line(&mut line)?;
    Ok(matches!(
        line.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

#[tokio::main]
async fn main() {
    let args = Cli::parse();
    let result = match CliEnv::from_process() {
        Ok(cli) => run(&cli, args).await,
        Err(e) => Err(e),
    };
    if let Err(e) = result {
        eprintln!("Error: {e:#}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_read_answer() {
        let answer = |text: &str| read_answer(&mut text.as_bytes()).unwrap();
        assert!(answer("y\n"));
        assert!(answer("Yes\n"));
        assert!(answer("  YES  \n"));
        assert!(!answer("n\n"));
        assert!(!answer("\n"));
        assert!(!answer("yep\n"));
        // stdin が閉じている (何も読めない) ときは No
        assert!(!answer(""));
        // 読むのは 1 行だけ
        let mut two = "n\ny\n".as_bytes();
        assert!(!read_answer(&mut two).unwrap());
        assert!(read_answer(&mut two).unwrap());
    }
}
