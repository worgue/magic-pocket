//! `pocket context`: runtime の `pocket.context` と同じ JSON (マスク済み、indent 2)。
//!
//! Context の導出は `magic_pocket_settings::context` (純粋層) にあり、ここでは外部入力
//! ([`ExternalInputs`]) を AWS (Route53 / Secrets Manager)・git・ファイルシステムで
//! 実装する。AWS の client は必要になったときだけ作る (hosted zone も managed secret も
//! 引かない設定なら AWS の認証情報は要らない)。

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::Result;
use magic_pocket_settings::context::{Context, ContextInputs, ExternalInputs, HostedZone};
use magic_pocket_settings::{mask_secret_values, pyjson, Settings};
use tokio::runtime::Handle;

use crate::aws_util::Sdk;
use crate::cli_env::CliEnv;
use crate::status::sink::Sink;

pub async fn print_context(cli: &CliEnv, stage: &str, sink: &mut dyn Sink) -> Result<()> {
    let (context, _toml_dir) = load_context(cli, stage)?;
    let masked = mask_secret_values(&context.to_json());
    sink.print(&pyjson::dumps_indent2(&masked));
    Ok(())
}

/// `cli.cwd` から上へ辿って pocket.toml を探す (runtime lib の `find_toml_path` と同じ探し方。
/// 起点がプロセスの cwd ではなく `cli.cwd`)
pub fn find_toml_path(cli: &CliEnv) -> Result<PathBuf> {
    let mut dir = cli.cwd.as_path();
    loop {
        let candidate = dir.join("pocket.toml");
        if candidate.exists() {
            return Ok(candidate);
        }
        match dir.parent() {
            Some(parent) => dir = parent,
            None => return Err(magic_pocket_rs::error::PocketError::TomlNotFound.into()),
        }
    }
}

/// pocket.toml を探して stage の Context を作る (Python の `Context.from_toml`)。
///
/// 読み込み中の advisory と構築中の log / warning は stderr に出す。戻り値の 2 つ目は
/// pocket.toml のディレクトリ (相対パスの基準)。tokio の multi-thread runtime 上で呼ぶ
pub fn load_context(cli: &CliEnv, stage: &str) -> Result<(Context, PathBuf)> {
    load(cli, stage, true)
}

/// [`load_context`] と同じだが、AWS に何も書かない (削除予約中の managed secret を
/// 復元せず、無いものとして扱う)。`status` 用
pub fn load_context_read_only(cli: &CliEnv, stage: &str) -> Result<(Context, PathBuf)> {
    load(cli, stage, false)
}

fn load(cli: &CliEnv, stage: &str, restore_secrets: bool) -> Result<(Context, PathBuf)> {
    let toml_path = find_toml_path(cli)?;
    let (settings, advisories) = Settings::load_in(&toml_path, stage, &cli.cwd)?;
    for advisory in advisories {
        eprintln!("{}", advisory.message);
    }
    // managed_assets 等の相対パスは pocket.toml のディレクトリ基準
    let base_dir = toml_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    let external = AwsExternal {
        handle: Handle::current(),
        cli,
        base_dir: base_dir.clone(),
        restore_secrets,
    };
    let inputs = ContextInputs {
        env: cli.vars(),
        external: &external,
    };
    // 外部入力の trait は同期 API なので、AWS 呼び出しは block_in_place で待つ
    let (context, messages) =
        tokio::task::block_in_place(|| Context::from_settings(&settings, &inputs))?;
    // Python 版の echo.log / echo.warning (stderr) と同じ文言
    for m in messages {
        eprintln!("{}", m.message);
    }
    Ok((context, base_dir))
}

struct AwsExternal<'a> {
    handle: Handle,
    cli: &'a CliEnv,
    /// pocket.toml のディレクトリ (dir_files の相対パスの基準)
    base_dir: PathBuf,
    /// 削除予約中の managed secret を復元してから読むか
    restore_secrets: bool,
}

impl AwsExternal<'_> {
    /// AWS の設定は、必要になったときに読む
    fn sdk(&self) -> &Sdk {
        self.handle.block_on(self.cli.sdk())
    }
}

impl ExternalInputs for AwsExternal<'_> {
    fn hosted_zones(&self) -> Result<Vec<HostedZone>, String> {
        let client: aws_sdk_route53::Client = self.sdk().default_client();
        let res = self
            .handle
            .block_on(client.list_hosted_zones().send())
            .map_err(|e| format!("Route53 list_hosted_zones に失敗しました: {e:?}"))?;
        if res.is_truncated() {
            return Err(
                "Route53 hosted zone list is truncated. Please set hosted_zone_id.".to_string(),
            );
        }
        Ok(res
            .hosted_zones()
            .iter()
            .map(|z| HostedZone {
                name: z.name().to_string(),
                id: z.id().to_string(),
            })
            .collect())
    }

    /// Python の `SecretsManager._pocket_secrets_response` と同じく、削除予定
    /// (InvalidRequest) の secret は restore してから読む (read only のときは無い扱い)
    fn managed_secret_arn(&self, pocket_key: &str, region: &str) -> Result<Option<String>, String> {
        let client: aws_sdk_secretsmanager::Client = self.sdk().client(region);
        let first = self
            .handle
            .block_on(client.get_secret_value().secret_id(pocket_key).send());
        match first {
            Ok(res) => Ok(res.arn().map(str::to_string)),
            Err(e) => {
                let service = e.into_service_error();
                if service.is_resource_not_found_exception() {
                    return Ok(None);
                }
                if !service.is_invalid_request_exception() {
                    return Err(format!(
                        "Secrets Manager get_secret_value ({pocket_key}) に失敗しました: {service:?}"
                    ));
                }
                if !self.restore_secrets {
                    return Ok(None);
                }
                self.handle
                    .block_on(client.restore_secret().secret_id(pocket_key).send())
                    .map_err(|e| format!("restore_secret ({pocket_key}) に失敗しました: {e:?}"))?;
                let res = self
                    .handle
                    .block_on(client.get_secret_value().secret_id(pocket_key).send())
                    .map_err(|e| {
                        format!("get_secret_value ({pocket_key}) に失敗しました: {e:?}")
                    })?;
                Ok(res.arn().map(str::to_string))
            }
        }
    }

    /// git は [`CliEnv`] の PATH から探し、[`CliEnv`] の環境変数で実行する (本番では、この
    /// process の環境変数と同じ)
    fn git_short_hash(&self) -> Option<String> {
        let path = self.cli.var("PATH")?;
        let git = std::env::split_paths(path)
            .map(|dir| dir.join("git"))
            .find(|candidate| candidate.is_file())?;
        let out = Command::new(git)
            .args(["rev-parse", "--short", "HEAD"])
            .current_dir(&self.cli.cwd)
            .env_clear()
            .envs(self.cli.vars())
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    fn dir_files(&self, dir: &str) -> Option<Vec<String>> {
        let path = self.base_dir.join(dir);
        if !path.is_dir() {
            return None;
        }
        let entries = std::fs::read_dir(&path).ok()?;
        Some(
            entries
                .filter_map(|e| e.ok())
                .filter(|e| e.path().is_file())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    //! `pocket context` の stdout が、runtime (Python) の Context から作った vector
    //! (`tests/data/context_vectors` の `masked_text`) と一致すること。
    //!
    //! Context の導出そのものは `magic-pocket-settings` のテストが同じ vector で見る。ここで
    //! 足すのは、外部入力を AWS (Route53 / Secrets Manager)・git・ファイルから読む側

    use std::path::Path;

    use super::*;
    use crate::stack::testing::{read_json, repo_root};
    use crate::status::sink::Recorded;
    use crate::testing::external::{external_rules, place_external};
    use crate::testing::{cli_env, mock_sdk, Project};

    fn vectors(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).expect("vector の dir") {
            let path = entry.expect("dir entry").path();
            if path.is_dir() {
                vectors(&path, out);
            } else if path.extension().is_some_and(|e| e == "json") {
                out.push(path);
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_context_output_matches_vectors() {
        let root = repo_root();
        let mut paths = Vec::new();
        vectors(&root.join("tests/data/context_vectors"), &mut paths);
        paths.sort();
        let mut checked = 0;
        for path in paths {
            let vector = read_json(&path);
            // エラーになる入力の vector は magic-pocket-settings のテストが見る
            let Some(expected) = vector["masked_text"].as_str() else {
                continue;
            };
            let input = vector["input"].as_str().expect("input");
            let toml = std::fs::read_to_string(root.join(input)).expect("toml");
            let prj = Project::new(&toml);
            let fallback = vector["context"]["project_name_fallback"]
                .as_str()
                .expect("name");
            prj.write(
                "pyproject.toml",
                &format!("[project]\nname = \"{fallback}\"\n"),
            );
            let external = &vector["external"];
            let bin = place_external(&prj, external);
            let mut vars = vec![("PATH", bin.as_str())];
            let env = vector["context"]["env"].as_object().expect("env");
            for (name, value) in env {
                vars.push((name.as_str(), value.as_str().expect("value")));
            }
            let rules = external_rules(external);
            let sdk = mock_sdk(&rules.iter().collect::<Vec<_>>());
            let cli = cli_env(&prj.root, &vars, sdk);
            let stage = vector["stage"].as_str().expect("stage");

            let mut sink = Recorded::default();
            print_context(&cli, stage, &mut sink)
                .await
                .unwrap_or_else(|e| panic!("{}: {e:#}", path.display()));
            assert_eq!(sink.stdout(), format!("{expected}\n"), "{}", path.display());
            checked += 1;
        }
        // vector を読めていないまま通るのを防ぐ
        assert!(checked >= 40, "{checked}");
    }
}
