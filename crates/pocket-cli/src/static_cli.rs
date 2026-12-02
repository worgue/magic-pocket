//! `pocket static …`: 内容 hash の immutable key で配信する静的ファイル (object_hash) の操作。
//!
//! 引数の定義と、publisher ([`StaticPublisher`]) を組んで実行する入口。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, Result};
use clap::{Args, Subcommand};
use magic_pocket_rs::config::load_static_config_from_path;

use crate::cli_env::CliEnv;
use crate::context::find_toml_path;
use crate::publisher::{status_report, status_report_for_maps, PublishOptions, StaticPublisher};
use crate::status::sink::Sink;

#[derive(Args, Clone)]
pub struct Target {
    /// stage 名
    #[arg(long, env = "POCKET_DEPLOY_STAGE")]
    stage: String,
    /// 対象の cloudfront 名 (省略時は全部)
    #[arg(long)]
    name: Option<String>,
    /// 対象 route の ref か path_pattern (省略時は object_hash の全 route)
    #[arg(long = "route")]
    route_ref: Option<String>,
}

#[derive(Args, Clone)]
pub struct Jobs {
    /// hash / upload の並列数
    #[arg(long, default_value_t = 8)]
    jobs: usize,
}

#[derive(Subcommand)]
pub enum StaticCommand {
    /// sources を hash し、無い key だけ上げて release を切り替える
    ///
    /// 既定は commit 済みの map と照合する (prod 向け)。hash のずれ・map に無いファイル・
    /// map にあってローカルにも S3 にも無い path はエラーで止まる。途中で止まっても
    /// 再実行で続きから進む (上げ終わった key は skip)
    Publish {
        #[command(flatten)]
        target: Target,
        #[command(flatten)]
        jobs: Jobs,
        /// ローカルから map を作り直してから publish する (dev 向け。map は commit)
        #[arg(long)]
        hash_generate: bool,
        /// map が未 commit / 作業ツリーと差があっても publish する
        #[arg(long)]
        allow_dirty: bool,
        /// S3 に既にある key も HEAD で内容を照合する (既定は hash 付き名は skip)
        #[arg(long)]
        verify_existing: bool,
        /// route の設定の map の代わりに使う map (相対 path は実行した dir から。route を 1 つに絞る)
        #[arg(long, value_name = "FILE")]
        map: Option<PathBuf>,
        /// object と release 表だけを上げ、current を切り替えない (切り替えは `static switch`)
        #[arg(long)]
        no_switch: bool,
    },
    /// current を、上げ済みの release に切り替える (upload はしない)
    ///
    /// 切り替え先は map (`--map`) か release id (`--release`) で指定する。release 表と、表が
    /// 参照する object が S3 にあることを確かめてから current を書く。並行する publish /
    /// switch が current を書いていたら競合として止まる
    Switch {
        #[command(flatten)]
        target: Target,
        /// 切り替え先の release の map (相対 path は実行した dir から)
        #[arg(
            long,
            value_name = "FILE",
            conflicts_with = "release",
            required_unless_present = "release"
        )]
        map: Option<PathBuf>,
        /// 切り替え先の release id (16 桁の hex。map が手元に無いときの切り戻し用)
        #[arg(long, value_name = "ID")]
        release: Option<String>,
    },
    /// 既存の平置き key (同じ prefix の path そのまま) から hashed key を copy で作る
    ///
    /// 内容が一致する (ETag = MD5) 平置き key があれば CopyObject、無ければ通常の upload。
    /// deploy_hash / content_hash からの移行で、同じ内容を host から上げ直さない publish
    Adopt {
        #[command(flatten)]
        target: Target,
        #[command(flatten)]
        jobs: Jobs,
        /// publish と同じ
        #[arg(long)]
        hash_generate: bool,
        /// publish と同じ
        #[arg(long)]
        allow_dirty: bool,
    },
    /// map (path → 内容 hash) の操作
    Hash {
        #[command(subcommand)]
        command: HashCommand,
    },
    /// release が参照する object を全部消す (current と release 表は残す)
    ///
    /// 消してから次の publish までの間、その route の URL は 404 になる (配信を止める
    /// 操作)。purge → publish で同じ内容は同じ key に戻るので URL は変わらない
    Purge {
        #[command(flatten)]
        target: Target,
        /// 削除せず件数だけ表示
        #[arg(long)]
        dry_run: bool,
        /// 確認プロンプトをスキップ
        #[arg(long, short = 'y')]
        yes: bool,
    },
    /// current の release と、ローカル map の release の一致を表示する
    Status {
        #[command(flatten)]
        target: Target,
        /// 設定の map の代わりに current と比べる map (複数可。route を 1 つに絞る)
        #[arg(long, value_name = "FILE")]
        map: Vec<PathBuf>,
    },
}

#[derive(Subcommand)]
pub enum HashCommand {
    /// ローカルの sources を hash して map を書く (upload はしない)
    Generate {
        #[command(flatten)]
        target: Target,
        #[command(flatten)]
        jobs: Jobs,
    },
}

async fn get_publishers(
    cli: &CliEnv,
    target: &Target,
    jobs: usize,
) -> Result<Vec<StaticPublisher>> {
    let toml_path = find_toml_path(cli)?;
    let config = load_static_config_from_path(&toml_path, &target.stage)?;
    if config.cloudfront_names.is_empty() {
        bail!("cloudfront is not configured for this stage");
    }
    let Some(bucket) = config.s3_bucket_name.clone() else {
        bail!("s3 is not configured for this stage");
    };
    let base_dir: PathBuf = toml_path.parent().map(PathBuf::from).unwrap_or_default();
    if let Some(name) = &target.name {
        if !config.cloudfront_names.contains(name) {
            bail!("cloudfront '{name}' is not configured");
        }
    }
    let s3 = cli.static_s3(&config.region).await;
    let mut publishers = Vec::new();
    for route in config.static_routes {
        if target.name.as_ref().is_some_and(|n| *n != route.cloudfront) {
            continue;
        }
        if let Some(r) = &target.route_ref {
            let url_pattern = format!("{}*", route.url_prefix);
            if route.route_ref.as_deref() != Some(r.as_str()) && *r != url_pattern {
                continue;
            }
        }
        publishers.push(StaticPublisher::new(
            route,
            bucket.clone(),
            base_dir.clone(),
            jobs,
            s3.clone(),
        ));
    }
    if publishers.is_empty() {
        bail!(
            "versioning = \"object_hash\" の route がありません{}",
            target
                .route_ref
                .as_ref()
                .map(|r| format!(" (route {r})"))
                .unwrap_or_default()
        );
    }
    Ok(publishers)
}

/// map や release を名指しするコマンド用: 対象の route がちょうど 1 つであることを確かめて返す
/// (`what` はエラー文の主語。`--map` / `switch`)
fn single_publisher(mut publishers: Vec<StaticPublisher>, what: &str) -> Result<StaticPublisher> {
    if publishers.len() != 1 {
        bail!(
            "{what} は route を 1 つに絞って指定してください (--name / --route)。対象: {}",
            publishers
                .iter()
                .map(|p| p.route_label())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    Ok(publishers.remove(0))
}

/// `--map` の path を、コマンドを実行した dir からの絶対 path にする
fn absolute_map_path(cli: &CliEnv, path: &Path) -> PathBuf {
    cli.cwd.join(path)
}

/// `pocket static <command>` を実行する。`confirm` は削除の前の確認 (`[y/N]`)
pub async fn run(
    cli: &CliEnv,
    command: StaticCommand,
    sink: &mut dyn Sink,
    confirm: &dyn Fn(&str) -> Result<bool>,
) -> Result<()> {
    match command {
        StaticCommand::Publish {
            target,
            jobs,
            hash_generate,
            allow_dirty,
            verify_existing,
            map,
            no_switch,
        } => {
            let mut publishers = get_publishers(cli, &target, jobs.jobs).await?;
            if let Some(map) = &map {
                let mut publisher = single_publisher(publishers, "--map")?;
                publisher.map_override = Some(absolute_map_path(cli, map));
                publishers = vec![publisher];
            }
            for publisher in publishers {
                Arc::new(publisher)
                    .publish(
                        PublishOptions {
                            hash_generate,
                            allow_dirty,
                            adopt: false,
                            verify_existing,
                            switch: !no_switch,
                        },
                        sink,
                    )
                    .await?;
            }
        }
        StaticCommand::Switch {
            target,
            map,
            release,
        } => {
            let publisher = single_publisher(get_publishers(cli, &target, 8).await?, "switch")?;
            match (map, release) {
                (Some(map), _) => {
                    let static_map = publisher.read_map_at(&absolute_map_path(cli, &map))?;
                    publisher
                        .switch(
                            &static_map.release_id(),
                            Some(&static_map.content_sha256()),
                            sink,
                        )
                        .await?;
                }
                (None, Some(release)) => publisher.switch(&release, None, sink).await?,
                (None, None) => bail!("--map か --release を指定してください"),
            }
        }
        StaticCommand::Adopt {
            target,
            jobs,
            hash_generate,
            allow_dirty,
        } => {
            for publisher in get_publishers(cli, &target, jobs.jobs).await? {
                Arc::new(publisher)
                    .publish(
                        PublishOptions {
                            hash_generate,
                            allow_dirty,
                            adopt: true,
                            verify_existing: false,
                            switch: true,
                        },
                        sink,
                    )
                    .await?;
            }
        }
        StaticCommand::Hash {
            command: HashCommand::Generate { target, jobs },
        } => {
            for publisher in get_publishers(cli, &target, jobs.jobs).await? {
                let mut files = publisher.enumerate_sources()?;
                publisher.hash_files(&mut files).await?;
                let static_map = publisher.build_map(&files)?;
                let path = publisher.write_map(&static_map)?;
                sink.note(&format!(
                    "[{}] {} を書きました ({} 件, release {})",
                    publisher.route_label(),
                    path.display(),
                    files.len(),
                    static_map.release_id()
                ));
            }
        }
        StaticCommand::Purge {
            target,
            dry_run,
            yes,
        } => {
            let publishers = get_publishers(cli, &target, 8).await?;
            let mut targets: Vec<(StaticPublisher, Vec<String>)> = Vec::new();
            for publisher in publishers {
                let keys = publisher.purge(true).await?;
                sink.note(&format!(
                    "[{}] 削除対象 {} 件",
                    publisher.route_label(),
                    keys.len()
                ));
                if !keys.is_empty() {
                    targets.push((publisher, keys));
                }
            }
            let total: usize = targets.iter().map(|(_, k)| k.len()).sum();
            if total == 0 {
                sink.note("削除対象はありません");
                return Ok(());
            }
            if dry_run {
                sink.note(&format!("--dry-run のため削除しません ({total} 件)"));
                return Ok(());
            }
            sink.note("消してから次の publish までの間、この route の URL は 404 になります");
            if !yes && !confirm(&format!("上記 {total} 件を削除しますか？"))? {
                bail!("Aborted!");
            }
            for (publisher, _) in &targets {
                let deleted = publisher.purge(false).await?;
                sink.note(&format!(
                    "[{}] {} 件を削除しました",
                    publisher.route_label(),
                    deleted.len()
                ));
            }
            sink.note(&format!("{total} 件を削除しました"));
        }
        StaticCommand::Status { target, map } if !map.is_empty() => {
            let publisher = single_publisher(get_publishers(cli, &target, 8).await?, "--map")?;
            let maps: Vec<PathBuf> = map.iter().map(|m| absolute_map_path(cli, m)).collect();
            let report = status_report_for_maps(&publisher, &maps).await?;
            sink.print(&serde_json::to_string_pretty(&report)?);
            let label = publisher.route_label();
            if let Some(matched) = report["matched_map"].as_str() {
                sink.note(&format!("[{label}] current は {matched} と一致しています"));
            } else if let Some(current) = report.get("current_release").and_then(|v| v.as_str()) {
                sink.note(&format!(
                    "[{label}] current ({current}) は指定した map のどれとも一致しません"
                ));
            } else {
                sink.note(&format!("[{label}] まだ publish されていません"));
            }
        }
        StaticCommand::Status { target, .. } => {
            for publisher in get_publishers(cli, &target, 8).await? {
                let report = status_report(&publisher).await?;
                sink.print(&serde_json::to_string_pretty(&report)?);
                let label = publisher.route_label();
                if report["in_sync"].as_bool() == Some(true) {
                    sink.note(&format!("[{label}] current は map と一致しています"));
                } else if let Some(current) = report.get("current_release").and_then(|v| v.as_str())
                {
                    sink.note(&format!(
                        "[{label}] current ({current}) と map ({}) が違います",
                        report
                            .get("map_release")
                            .and_then(|v| v.as_str())
                            .unwrap_or("無し")
                    ));
                } else {
                    sink.note(&format!("[{label}] まだ publish されていません"));
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
