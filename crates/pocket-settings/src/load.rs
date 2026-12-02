//! pocket.toml の読み込み。前処理は Python の `Settings.from_toml` と同じ順:
//! generator version → top-level key → stage → stage 上書きの merge → stage
//! table の除去 → `stage` の注入 → 廃止キーの案内 → deserialize → validator。

use std::path::{Path, PathBuf};

#[cfg(feature = "context")]
use crate::context::{GeneralContext, VpcContext};
use crate::error::{from_serde, path, SettingsError};
use crate::model::cloudfront::reject_legacy_route_keys;
use crate::model::misc::fill_default_scheduler;
use crate::model::provisioning::reject_removed_keys;
use crate::model::{Settings, TOP_LEVEL_KEYS};
use crate::types::mark_datetimes;

/// 読み込みに使うファイル以外の入力。純粋層 (`Settings::from_parts`) はこれだけを見る
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoadContext {
    /// `[general] project_name` を省略したときの値 (Python では pyproject.toml の
    /// `project.name`、無ければ cwd 名)
    pub project_name_fallback: String,
}

/// 検証は通ったが知らせたいこと (Python では stderr に出す警告)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Advisory {
    pub message: String,
}

impl Settings {
    /// ファイルと環境 (cwd・環境変数) から読む。
    pub fn load(toml_path: &Path, stage: &str) -> Result<(Settings, Vec<Advisory>), SettingsError> {
        Settings::load_in(toml_path, stage, &current_dir()?)
    }

    /// [`Settings::load`] と同じだが、cwd (project 名の既定を探す起点) を呼び出し側が渡す
    pub fn load_in(
        toml_path: &Path,
        stage: &str,
        cwd: &Path,
    ) -> Result<(Settings, Vec<Advisory>), SettingsError> {
        let text = std::fs::read_to_string(toml_path).map_err(|e| {
            SettingsError::value(
                Vec::new(),
                format!("{} を読めません: {e}", toml_path.display()),
            )
        })?;
        let ctx = LoadContext {
            project_name_fallback: project_name_fallback(cwd),
        };
        Settings::from_parts(&text, stage, &ctx)
    }

    #[cfg(feature = "context")]
    /// stage を指定しないときの `[vpc]` (Python の `VpcContext.from_toml`)。
    ///
    /// `[general]` と top-level の `[vpc]` だけを読み、stage の上書きは見ない。
    /// `[vpc]` が無ければ `None`
    pub fn load_common_vpc(toml_path: &Path) -> Result<Option<VpcContext>, SettingsError> {
        Settings::load_common_vpc_in(toml_path, &current_dir()?)
    }

    #[cfg(feature = "context")]
    /// [`Settings::load_common_vpc`] と同じだが、cwd を呼び出し側が渡す
    pub fn load_common_vpc_in(
        toml_path: &Path,
        cwd: &Path,
    ) -> Result<Option<VpcContext>, SettingsError> {
        let text = std::fs::read_to_string(toml_path).map_err(|e| {
            SettingsError::value(
                Vec::new(),
                format!("{} を読めません: {e}", toml_path.display()),
            )
        })?;
        let ctx = LoadContext {
            project_name_fallback: project_name_fallback(cwd),
        };
        Settings::common_vpc_from_parts(&text, &ctx)
    }

    #[cfg(feature = "context")]
    /// stage を指定しないときの `GeneralContext` (Python の `GeneralContext.from_toml`)。
    ///
    /// `[general]` だけを読み、stage の上書き (`[<stage>.general]`) は見ない
    pub fn load_general_context(toml_path: &Path) -> Result<GeneralContext, SettingsError> {
        Settings::load_general_context_in(toml_path, &current_dir()?)
    }

    #[cfg(feature = "context")]
    /// [`Settings::load_general_context`] と同じだが、cwd を呼び出し側が渡す
    pub fn load_general_context_in(
        toml_path: &Path,
        cwd: &Path,
    ) -> Result<GeneralContext, SettingsError> {
        let text = std::fs::read_to_string(toml_path).map_err(|e| {
            SettingsError::value(
                Vec::new(),
                format!("{} を読めません: {e}", toml_path.display()),
            )
        })?;
        let ctx = LoadContext {
            project_name_fallback: project_name_fallback(cwd),
        };
        Settings::general_context_from_parts(&text, &ctx)
    }

    #[cfg(feature = "context")]
    /// [`Settings::load_general_context`] の純粋層
    pub fn general_context_from_parts(
        toml_text: &str,
        ctx: &LoadContext,
    ) -> Result<GeneralContext, SettingsError> {
        let data: toml::Table =
            toml::from_str(toml_text).map_err(|e| SettingsError::syntax(e.to_string()))?;
        let stages = stages(&data)?;
        let Some(stage) = stages.first() else {
            return Err(SettingsError::value(Vec::new(), "general.stages が空です"));
        };
        // stage の table を落とした最小の toml を、通常の読み込みに通す
        let mut minimal = toml::Table::new();
        if let Some(value) = data.get("general") {
            minimal.insert("general".to_string(), value.clone());
        }
        let text = toml::to_string(&minimal).map_err(|e| SettingsError::syntax(e.to_string()))?;
        let (settings, _) = Settings::from_parts(&text, stage, ctx)?;
        GeneralContext::from_general_settings(&settings.general)
            .map_err(|e| SettingsError::value(Vec::new(), e.0))
    }

    #[cfg(feature = "context")]
    /// stage の `[vpc]` の Context (Python の `VpcContext.from_settings`)。宣言が無ければ `None`
    pub fn vpc_context(&self) -> Option<VpcContext> {
        self.vpc
            .as_ref()
            .map(|vpc| VpcContext::from_settings(vpc, &self.general))
    }

    #[cfg(feature = "context")]
    /// [`Settings::load_common_vpc`] の純粋層
    pub fn common_vpc_from_parts(
        toml_text: &str,
        ctx: &LoadContext,
    ) -> Result<Option<VpcContext>, SettingsError> {
        let data: toml::Table =
            toml::from_str(toml_text).map_err(|e| SettingsError::syntax(e.to_string()))?;
        let stages = stages(&data)?;
        let Some(stage) = stages.first() else {
            return Ok(None);
        };
        // stage の table を落とした最小の toml を、通常の読み込みに通す
        let mut minimal = toml::Table::new();
        for key in ["general", "vpc"] {
            if let Some(value) = data.get(key) {
                minimal.insert(key.to_string(), value.clone());
            }
        }
        let text = toml::to_string(&minimal).map_err(|e| SettingsError::syntax(e.to_string()))?;
        let (settings, _) = Settings::from_parts(&text, stage, ctx)?;
        Ok(settings.vpc_context())
    }

    /// toml の本文と明示の入力だけから読む (ファイル・環境を見ない)。
    pub fn from_parts(
        toml_text: &str,
        stage: &str,
        ctx: &LoadContext,
    ) -> Result<(Settings, Vec<Advisory>), SettingsError> {
        let mut data: toml::Table =
            toml::from_str(toml_text).map_err(|e| SettingsError::syntax(e.to_string()))?;
        let stages = stages(&data)?;
        check_keys(&data, &stages)?;
        check_stage(stage, &stages)?;
        if let Some(toml::Value::Table(over)) = data.get(stage).cloned() {
            deep_merge(&mut data, &over);
        }
        for s in &stages {
            data.remove(s);
        }
        data.insert("stage".to_string(), toml::Value::String(stage.to_string()));
        fill_project_name(&mut data, &ctx.project_name_fallback);
        resolve_vpc(&mut data)?;
        accept_build_string(&mut data);
        fill_default_scheduler(&mut data);
        reject_legacy_keys(&data)?;
        reject_legacy_route_keys(&data)?;
        reject_removed_keys(&data)?;
        let mut data = toml::Value::Table(data);
        mark_datetimes(&mut data);
        let mut settings: Settings = serde_path_to_error::deserialize(data).map_err(from_serde)?;
        settings.validate()?;
        let advisories = settings.advisories();
        Ok((settings, advisories))
    }
}

fn current_dir() -> Result<std::path::PathBuf, SettingsError> {
    std::env::current_dir()
        .map_err(|e| SettingsError::value(Vec::new(), format!("cwd を取得できません: {e}")))
}

/// pyproject.toml を cwd から上方向に探し、`project.name` を返す。
/// 無ければ cwd 名 (Python の `get_project_name`)
fn project_name_fallback(cwd: &Path) -> String {
    let cwd_name = || {
        cwd.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    let Some(pyproject) = find_upward(cwd, "pyproject.toml") else {
        return cwd_name();
    };
    let name = std::fs::read_to_string(pyproject)
        .ok()
        .and_then(|text| text.parse::<toml::Table>().ok())
        .and_then(|t| {
            t.get("project")?
                .get("name")?
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        });
    name.unwrap_or_else(cwd_name)
}

fn find_upward(start: &Path, name: &str) -> Option<PathBuf> {
    start
        .ancestors()
        .map(|dir| dir.join(name))
        .find(|p| p.is_file())
}

/// `[general] stages`。前処理 (key・stage の検査) がこれを使うので先に取り出す
fn stages(data: &toml::Table) -> Result<Vec<String>, SettingsError> {
    let general = match data.get("general") {
        None => {
            return Err(SettingsError {
                path: path(&["general"]),
                kind: crate::ErrorKind::Missing,
                message: "Field required".to_string(),
            })
        }
        Some(toml::Value::Table(t)) => t,
        Some(_) => {
            return Err(SettingsError {
                path: path(&["general"]),
                kind: crate::ErrorKind::Type,
                message: "Input should be a valid dictionary".to_string(),
            })
        }
    };
    let type_error = || SettingsError {
        path: path(&["general", "stages"]),
        kind: crate::ErrorKind::Type,
        message: "Input should be a valid list of strings".to_string(),
    };
    match general.get("stages") {
        None => Err(SettingsError {
            path: path(&["general", "stages"]),
            kind: crate::ErrorKind::Missing,
            message: "Field required".to_string(),
        }),
        Some(toml::Value::Array(a)) => a
            .iter()
            .map(|v| v.as_str().map(str::to_string).ok_or_else(type_error))
            .collect(),
        Some(_) => Err(type_error()),
    }
}

fn check_keys(data: &toml::Table, stages: &[String]) -> Result<(), SettingsError> {
    for key in data.keys() {
        // 旧 [awscontainer] / [upstash] は移行案内 (reject_legacy_keys /
        // reject_removed_keys) に任せる
        let valid = TOP_LEVEL_KEYS.contains(&key.as_str())
            || stages.iter().any(|s| s == key)
            || key == "awscontainer"
            || key == "upstash";
        if !valid {
            return Err(SettingsError::value(
                Vec::new(),
                format!(
                    "invalid key {key} in pocket.toml\nIf it's a stage name, add it to stages."
                ),
            ));
        }
    }
    Ok(())
}

fn check_stage(stage: &str, stages: &[String]) -> Result<(), SettingsError> {
    if stages.iter().any(|s| s == stage) {
        return Ok(());
    }
    let listed: Vec<String> = stages.iter().map(|s| format!("'{s}'")).collect();
    Err(SettingsError::value(
        Vec::new(),
        format!(
            "ステージ '{stage}' は pocket.toml に定義されていません。\n  定義済みステージ: [{}]\n  \
             --stage オプションまたは POCKET_DEPLOY_STAGE 環境変数を確認してください。",
            listed.join(", ")
        ),
    ))
}

/// table 同士は再帰で merge、それ以外 (配列・スカラー) は置き換える
fn deep_merge(base: &mut toml::Table, over: &toml::Table) {
    for (key, value) in over {
        match (base.get_mut(key), value) {
            (Some(toml::Value::Table(b)), toml::Value::Table(o)) => deep_merge(b, o),
            _ => {
                base.insert(key.clone(), value.clone());
            }
        }
    }
}

/// `[general] project_name` の既定 (Python の `default_factory=get_project_name`)
fn fill_project_name(data: &mut toml::Table, fallback: &str) {
    if let Some(toml::Value::Table(general)) = data.get_mut("general") {
        general
            .entry("project_name")
            .or_insert_with(|| toml::Value::String(fallback.to_string()));
    }
}

/// `use_vpc` から `container.<name>.vpc` と `rds.vpc` を決める (Python の `resolve_vpc`)。
/// 未指定は `[vpc]` があれば使う、true は `[vpc]` 必須、それ以外は使わない
fn resolve_vpc(data: &mut toml::Table) -> Result<(), SettingsError> {
    let vpc = data
        .get("vpc")
        .filter(|v| !matches!(v, toml::Value::Table(t) if t.is_empty()))
        .cloned();
    let mut sections: Vec<(String, &mut toml::Table)> = Vec::new();
    let (containers, rest): (Vec<_>, Vec<_>) = data
        .iter_mut()
        .filter(|(k, _)| *k == "container" || *k == "rds")
        .partition(|(k, _)| *k == "container");
    for (_, value) in containers {
        if let toml::Value::Table(containers) = value {
            for (name, c) in containers.iter_mut() {
                if let toml::Value::Table(c) = c {
                    sections.push((format!("container.{name}"), c));
                }
            }
        }
    }
    for (_, value) in rest {
        if let toml::Value::Table(rds) = value {
            sections.push(("rds".to_string(), rds));
        }
    }
    for (label, section) in sections {
        match section.remove("use_vpc") {
            None => {
                if let Some(vpc) = &vpc {
                    section.insert("vpc".to_string(), vpc.clone());
                }
            }
            Some(toml::Value::Boolean(true)) => {
                let Some(vpc) = &vpc else {
                    return Err(SettingsError::value(
                        Vec::new(),
                        format!("{label}.use_vpc=true ですが [vpc] が定義されていません"),
                    ));
                };
                section.insert("vpc".to_string(), vpc.clone());
            }
            // false (と true 以外の値) は VPC を使わない
            Some(_) => {}
        }
    }
    Ok(())
}

/// `build = "docker"` を `{ backend = "docker" }` と同じに読む (Python の
/// `BuildConfig.accept_string`)
fn accept_build_string(data: &mut toml::Table) {
    let Some(toml::Value::Table(containers)) = data.get_mut("container") else {
        return;
    };
    for (_, c) in containers.iter_mut() {
        let toml::Value::Table(c) = c else { continue };
        if let Some(toml::Value::String(backend)) = c.get("build").cloned() {
            let mut t = toml::Table::new();
            t.insert("backend".to_string(), toml::Value::String(backend));
            c.insert("build".to_string(), toml::Value::Table(t));
        }
    }
}

/// 廃止したキーを移行案内つきで拒否する (Python の `mode="before"` validator)。
/// 未知キーとして弾くより先に見る
fn reject_legacy_keys(data: &toml::Table) -> Result<(), SettingsError> {
    if data.contains_key("awscontainer") {
        return Err(SettingsError::value(
            Vec::new(),
            "[awscontainer] は廃止されました。[container.<name>] の dict 形式に\
             移行してください (container は複数宣言できます)。\n  \
             例) [awscontainer] → [container.mydjango]\n      \
             [awscontainer.handlers.wsgi] → [container.mydjango.handlers.wsgi]\n      \
             [sandbox.awscontainer] → [sandbox.container.mydjango]\n  \
             あわせて cloudfront routes / scheduler の handler 参照を \
             \"<container>.<handler>\" のドット記法に変更してください \
             (例: handler = \"mydjango.wsgi\")。移行手順は CHANGELOG 0.29.0 を参照。",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PathSeg;

    #[test]
    fn test_project_name_fallback_reads_pyproject_upward() {
        let dir = std::env::temp_dir().join(format!("pocket-settings-{}", std::process::id()));
        let sub = dir.join("a/b");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(
            dir.join("pyproject.toml"),
            "[project]\nname = \"from-pyproject\"\n",
        )
        .unwrap();
        assert_eq!(project_name_fallback(&sub), "from-pyproject");
        std::fs::write(dir.join("pyproject.toml"), "[tool.x]\n").unwrap();
        assert_eq!(project_name_fallback(&sub), "b");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn load_err(toml_text: &str, stage: &str) -> SettingsError {
        let ctx = LoadContext {
            project_name_fallback: "prj".to_string(),
        };
        Settings::from_parts(toml_text, stage, &ctx).unwrap_err()
    }

    const BASE: &str = "[general]\nregion = \"r\"\nstages = [\"dev\"]\n";

    #[cfg(feature = "context")]
    #[test]
    fn test_common_vpc_ignores_stage_override() {
        let ctx = LoadContext {
            project_name_fallback: "prj".to_string(),
        };
        let text = "[general]\nregion = \"ap-northeast-1\"\nstages = [\"prd\", \"dev\"]\n\
                    [vpc]\nref = \"main\"\nzone_suffixes = [\"a\"]\nnat_gateway = false\ninternet_gateway = false\n\
                    [prd.vpc]\nnat_gateway = true\ninternet_gateway = true\n\
                    [container.web]\nhandlers = {}\n";
        let vpc = Settings::common_vpc_from_parts(text, &ctx)
            .unwrap()
            .expect("[vpc] がある");
        assert_eq!(vpc.name, "main-pocket");
        assert!(!vpc.nat_gateway);
        assert_eq!(vpc.region, "ap-northeast-1");
        assert!(Settings::common_vpc_from_parts(BASE, &ctx)
            .unwrap()
            .is_none());
    }

    #[test]
    fn test_error_path_and_kind() {
        use crate::ErrorKind::*;
        let cases: &[(&str, &str, Vec<PathSeg>, crate::ErrorKind)] = &[
            ("[general]\nstages = [\"dev\"]\n", "dev", path(&["general", "region"]), Missing),
            ("[general]\nregion = \"r\"\nstages = [\"dev\"]\nfoo = 1\n", "dev", path(&["general", "foo"]), Extra),
            ("[general]\nregion = 5\nstages = [\"dev\"]\n", "dev", path(&["general", "region"]), Type),
            ("[general]\nregion = 1979-05-27\nstages = [\"dev\"]\n", "dev", path(&["general", "region"]), Type),
            ("[general]\nregion = \"r\"\nstages = [\"Dev\"]\n", "Dev", path(&["stage"]), Type),
            (&format!("{BASE}[iam]\nexternal_roles = \"yes\"\n"), "dev", path(&["iam", "external_roles"]), Type),
            (
                &format!("{BASE}[general.django_fallback.storages]\nstaticfiles = {{ store = \"filesystem\" }}\n"),
                "dev",
                path(&["general", "django_fallback"]),
                Value,
            ),
            (
                &format!("{BASE}[general.django_fallback.storages.default]\nstore = \"s3\"\n"),
                "dev",
                path(&["general", "django_fallback", "storages", "default"]),
                Value,
            ),
            ("[general]\nregion = \"r\"\nstages = [\"dev\"]\n", "prod", Vec::new(), Value),
            (&format!("{BASE}[foo]\n"), "dev", Vec::new(), Value),
            ("[general\n", "dev", Vec::new(), Syntax),
            (&format!("{BASE}[vpc]\nref = \"x\"\n"), "dev", path(&["vpc"]), Value),
            (&format!("{BASE}[vpc]\nref = \"x\"\nzone_suffixes = [\"ab\"]\n"), "dev", vec![PathSeg::Key("vpc".into()), PathSeg::Key("zone_suffixes".into()), PathSeg::Index(0)], Type),
            (&format!("{BASE}[vpc]\nref = \"x\"\nmanage = false\nefs = {{ local_mount_path = \"/tmp\" }}\n"), "dev", path(&["vpc", "efs", "local_mount_path"]), Type),
            (&format!("{BASE}[s3]\nbucket_name_format = \"Bad\"\n"), "dev", path(&["s3", "bucket_name_format"]), Type),
            (&format!("{BASE}[s3]\nlifecycle_rules = [{{ id = \"a\", prefix = \"\", expiration_days = 0 }}]\n"), "dev", vec![PathSeg::Key("s3".into()), PathSeg::Key("lifecycle_rules".into()), PathSeg::Index(0), PathSeg::Key("expiration_days".into())], Type),
            (&format!("{BASE}[s3]\nlifecycle_rules = [{{ id = \"a\", prefix = \"\" }}]\n"), "dev", vec![PathSeg::Key("s3".into()), PathSeg::Key("lifecycle_rules".into()), PathSeg::Index(0)], Value),
            (&format!("{BASE}[container.a]\nuse_vpc = true\n"), "dev", Vec::new(), Value),
            (&format!("{BASE}[container.Bad]\ndockerfile_path = \"D\"\n"), "dev", Vec::new(), Value),
            (&format!("{BASE}[ses]\n"), "dev", path(&["ses", "from_email"]), Missing),
            (&format!("{BASE}[scheduler.schedules.a]\nrate = \"1 day\"\nhandler = \"x.y\"\n"), "dev", Vec::new(), Value),
            (&format!("{BASE}[scheduler.schedules.a]\nhandler = \"x.y\"\n"), "dev", path(&["scheduler", "schedules", "a"]), Value),
            (&format!("{BASE}[scheduler.schedules.a]\nrate = 5\nhandler = \"x.y\"\n"), "dev", path(&["scheduler", "schedules", "a", "rate"]), Type),
            (&format!("{BASE}[scheduler.schedules.a]\nrate = \"1 day\"\nhandler = \"x.y\"\nmanage = \"m\"\n"), "dev", path(&["scheduler", "schedules", "a", "manage"]), Extra),
            (&format!("{BASE}[scheduler.schedules.a]\nrate = \"1 day\"\nhandler = \"x.y\"\nscheduler = \"pocket.django.management_lambda_scheduler\"\n"), "dev", path(&["scheduler", "schedules", "a", "manage"]), Missing),
            (&format!("{BASE}[inbound.a]\ndomain = \"m.example.com\"\nrecipients = []\nhandler = \"x.y\"\nretention_days = 30\ndelivery_alert = {{ enabled = false }}\n"), "dev", path(&["inbound", "a", "recipients"]), Type),
            (&format!("{BASE}[inbound.a]\ndomain = \"m.example.com\"\nrecipients = [\"a@other.com\"]\nhandler = \"x.y\"\nretention_days = 30\ndelivery_alert = {{ enabled = false }}\n"), "dev", path(&["inbound", "a"]), Value),
            (&format!("{BASE}[neon]\nproject_name = \"x\"\nprojectname = \"x\"\n"), "dev", path(&["neon", "projectname"]), Extra),
            (&format!("{BASE}[neon]\nproject_name = \"x\"\nskip_check_existing = true\n"), "dev", path(&["neon"]), Value),
            (&format!("{BASE}[neon]\n"), "dev", path(&["neon", "project_name"]), Missing),
            (&format!("{BASE}[neon]\nproject_name = \"x\"\npg_version = \"abc\"\n"), "dev", path(&["neon", "pg_version"]), Type),
            (&format!("{BASE}[upstash]\nbudget = 10\n"), "dev", Vec::new(), Value),
            (&format!("{BASE}[tidb]\nregion = \"us-east-1\"\n"), "dev", path(&["tidb"]), Value),
            (&format!("{BASE}[backup]\n"), "dev", path(&["backup"]), Value),
            (&format!("{BASE}[backup.dsql]\n"), "dev", Vec::new(), Value),
            (&format!("{BASE}[dsql]\n[backup.dsql.monthly]\ncold_storage_after_days = 30\ndelete_after_days = 100\n"), "dev", path(&["backup", "dsql", "monthly"]), Value),
            (&format!("{BASE}[dsql]\n[backup.rds.weekly]\ncold_storage_after_days = 30\n"), "dev", path(&["backup", "rds", "weekly", "cold_storage_after_days"]), Extra),
            (&format!("{BASE}[rds]\nbackup = {{ retention_days = 36 }}\n"), "dev", path(&["rds", "backup", "retention_days"]), Type),
            (&format!("{BASE}[rds]\nrotation_duration = \"25h\"\n"), "dev", path(&["rds", "rotation_duration"]), Type),
            (&format!("{BASE}[rds]\nmanaged = false\nsecret_arn = \"a\"\nsecurity_group_id = \"s\"\ndatabase = \"d\"\n"), "dev", path(&["rds"]), Value),
            (&format!("{BASE}[vpc]\nref = \"v\"\nzone_suffixes = [\"a\"]\n[container.a]\ndockerfile_path = \"D\"\n[rds]\n"), "dev", Vec::new(), Value),
            (&format!("{BASE}[cloudfront.w]\nroutes = [{{ is_default = true, origin_path = \"/a\" }}]\n"), "dev", Vec::new(), Value),
            (&format!("{BASE}[s3]\n[cloudfront.w]\nroutes = [{{ is_default = true }}]\n"), "dev", vec![PathSeg::Key("cloudfront".into()), PathSeg::Key("w".into()), PathSeg::Key("routes".into()), PathSeg::Index(0)], Value),
            (&format!("{BASE}[s3]\n[cloudfront.w]\nroutes = []\n"), "dev", path(&["cloudfront", "w"]), Value),
            (&format!("{BASE}[s3]\n[cloudfront.w]\nroutes = [{{ is_default = true, origin_path = \"/a\" }}]\nwaf = {{ rate_limits = [{{ limit = 5 }}] }}\n"), "dev", vec![PathSeg::Key("cloudfront".into()), PathSeg::Key("w".into()), PathSeg::Key("waf".into()), PathSeg::Key("rate_limits".into()), PathSeg::Index(0), PathSeg::Key("limit".into())], Type),
            (&format!("{BASE}[s3]\n[cloudfront.w]\nroutes = [{{ is_default = true, origin_path = \"/a\" }}]\nwaf = {{ allow_rules = [{{ header = \"bad-h\" }}] }}\n"), "dev", vec![PathSeg::Key("cloudfront".into()), PathSeg::Key("w".into()), PathSeg::Key("waf".into()), PathSeg::Key("allow_rules".into()), PathSeg::Index(0), PathSeg::Key("header".into())], Type),
            (&format!("{BASE}[s3]\n[cloudfront.w]\nroutes = [{{ is_default = true, origin_path = \"/a\", signed = true }}]\n"), "dev", Vec::new(), Value),
            (&format!("{BASE}[container.a]\ndockerfile_path = \"D\"\nplatform = \"x\"\n"), "dev", path(&["container", "a", "platform"]), Type),
            (&format!("{BASE}[container.a]\ndockerfile_path = \"D\"\nhandlers = {{ w = {{ command = \"c\", sqs = {{}} }} }}\n"), "dev", path(&["container", "a", "handlers", "w", "sqs"]), Value),
            (&format!("{BASE}[container.a]\ndockerfile_path = \"D\"\nhandlers = {{ w = {{ command = \"c\", timeout = \"30\" }} }}\n"), "dev", path(&["container", "a", "handlers", "w", "timeout"]), Type),
            (&format!("{BASE}[container.a]\ndockerfile_path = \"D\"\nsecrets = {{ managed = {{ \"bad-key\" = {{ type = \"password\" }} }} }}\n"), "dev", path(&["container", "a", "secrets", "managed", "bad-key", "[key]"]), Type),
            (&format!("{BASE}[container.a]\ndockerfile_path = \"D\"\nsecrets = {{ managed = {{ K = {{ type = \"password\", options = {{ c = true }} }} }} }}\n"), "dev", path(&["container", "a", "secrets", "managed", "K", "options", "c"]), Type),
            (&format!("{BASE}[container.a]\ndockerfile_path = \"D\"\nsecrets = {{ user = {{ K = {{ name = \"n\", type = \"neon_database_url\" }} }} }}\n"), "dev", path(&["container", "a", "secrets"]), Value),
            (&format!("{BASE}[container.a]\ndockerfile_path = \"D\"\nsecrets = {{ store = \"ssm\" }}\n[container.b]\ndockerfile_path = \"D\"\nsecrets = {{}}\n"), "dev", Vec::new(), Value),
        ];
        for (text, stage, want_path, want_kind) in cases {
            let e = load_err(text, stage);
            assert_eq!((&e.path, e.kind), (want_path, *want_kind), "{text}: {e}");
        }
    }

    #[test]
    fn test_double_prefix_advisory() {
        let text = format!(
            "{BASE}[s3]\n[cloudfront.w]\nroutes = [{{ is_default = true, origin_path = \"/spa\" }}, \
             {{ path_pattern = \"/static/*\", origin_path = \"/static\" }}]\n"
        );
        let ctx = LoadContext {
            project_name_fallback: "prj".to_string(),
        };
        let (_, advisories) = Settings::from_parts(&text, "dev", &ctx).unwrap();
        assert_eq!(advisories.len(), 1);
        assert_eq!(
            advisories[0].message,
            "S3 route origin_path = \"/static\" が path_pattern = \"/static/*\" と重複し、S3 key が \
             二重 prefix (static/static/...) になります。 origin_path を省略すると単一 prefix \
             (static/...) になり、S3 を直接操作する運用で prefix が直感的になります。"
        );
    }
    #[test]
    fn test_rds_without_vpc_container_is_an_advisory() {
        // container を外して RDS / VPC を撤去する途中: 検証では止めず、警告だけ出す
        let text = format!("{BASE}[vpc]\nref = \"main\"\nzone_suffixes = [\"a\", \"c\"]\n[rds]\n");
        let ctx = LoadContext {
            project_name_fallback: "prj".to_string(),
        };
        let (settings, advisories) = Settings::from_parts(&text, "dev", &ctx).unwrap();
        assert!(settings.rds_without_vpc_container());
        assert_eq!(advisories.len(), 1);
        assert!(advisories[0]
            .message
            .starts_with("[rds] を使える VPC 内の container がありません。"));

        // VPC 内の container があれば出さない
        let text = format!("{text}[container.a]\ndockerfile_path = \"D\"\n");
        let (settings, advisories) = Settings::from_parts(&text, "dev", &ctx).unwrap();
        assert!(!settings.rds_without_vpc_container());
        assert!(advisories.is_empty());
    }
}
