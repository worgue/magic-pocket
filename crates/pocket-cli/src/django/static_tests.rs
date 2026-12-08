//! `pocket django deploystatic` / `storage upload` を、一時の project dir と S3 の fake
//! ([`FakeS3`]) に対して入口 ([`run`]) から通すテスト。
//!
//! collectstatic は PATH に置いた偽の `uv` が代わりに行う (`uv run python manage.py
//! collectstatic …` の引数・環境変数・cwd を記録し、override の出力先にファイルを書く)。
//! Django の project は要らない

use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use clap::Parser;

use super::*;
use crate::status::sink::Recorded;
use crate::testing::s3::FakeS3;
use crate::testing::secrets::FakeSecrets;
use crate::testing::{cli_env, Project, REGION};

const BUCKET: &str = "dev-djstatic-pocket";

fn toml() -> String {
    format!(
        r#"
[general]
region = "{REGION}"
project_name = "djstatic"
stages = ["dev"]

[general.django_fallback.storages]
default = {{ store = "filesystem" }}
staticfiles = {{ store = "filesystem", static = true }}
media = {{ store = "filesystem", location = "data/media" }}

[s3]

[container.main]
dockerfile_path = "Dockerfile"

[container.main.handlers.wsgi]
command = "pocket.django.lambda_handlers.wsgi_handler"

[container.main.django]
project_dir = "app"

[container.main.django.storages]
default = {{ store = "filesystem" }}
staticfiles = {{ store = "s3", location = "static", static = true }}
media = {{ store = "s3", location = "media" }}
"#
    )
}

/// 偽の uv: 引数・cwd・環境変数を記録し、override の出力先に collectstatic の結果を書く。
/// `--link` のときは元のファイルへの symlink を置く (Django の collectstatic --link と同じ)
const FAKE_UV: &str = r#"#!/bin/sh
log="$FAKE_LOG"
echo "args: $*" > "$log"
echo "cwd: $(pwd)" >> "$log"
echo "backend: $POCKET_STATICFILES_BACKEND_OVERRIDE" >> "$log"
if [ -n "$FAKE_FAIL" ]; then exit "$FAKE_FAIL"; fi
out="$POCKET_STATICFILES_LOCATION_OVERRIDE"
mkdir -p "$out/css"
case "$*" in
  *--link*)
    ln -sf "$FAKE_SRC/a.css" "$out/css/a.css"
    ln -sf "$FAKE_SRC/b.js" "$out/b.js"
    ;;
  *)
    cp "$FAKE_SRC/a.css" "$out/css/a.css"
    cp "$FAKE_SRC/b.js" "$out/b.js"
    ;;
esac
"#;

#[derive(Parser)]
#[command(name = "django")]
struct Args {
    #[command(subcommand)]
    command: DjangoCommand,
}

/// django の project (偽の uv つき) と、その bucket
struct Django {
    prj: Project,
    s3: FakeS3,
    fake_bin: PathBuf,
}

impl Django {
    fn new() -> Self {
        let prj = Project::new(&toml());
        std::fs::create_dir(prj.root.join("app")).unwrap();
        prj.write("src/a.css", "body {}\n");
        prj.write("src/b.js", "console.log(1)\n");
        let fake_bin = prj.root.parent().unwrap().join("bin");
        std::fs::create_dir(&fake_bin).unwrap();
        let uv = fake_bin.join("uv");
        std::fs::write(&uv, FAKE_UV).unwrap();
        std::fs::set_permissions(&uv, std::fs::Permissions::from_mode(0o755)).unwrap();
        Self {
            prj,
            s3: FakeS3::with_bucket(BUCKET),
            fake_bin,
        }
    }

    fn build(&self) -> PathBuf {
        self.prj.root.join("pocket_cache/static_build/dev")
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.prj.root.join("uv.log")).unwrap()
    }

    fn keys(&self) -> BTreeSet<String> {
        self.s3.keys(BUCKET)
    }

    /// `pocket django <args>` を、偽の uv を PATH の先頭に置いた環境で実行する。
    /// 成功は stdout と stderr を繋いだ出力、失敗はエラー文
    async fn run(&self, args: &[&str], extra: &[(&str, &str)]) -> Result<String, String> {
        let argv = std::iter::once("django").chain(args.iter().copied());
        let parsed = Args::try_parse_from(argv).map_err(|e| e.to_string())?;
        // 偽の uv が sh / cp / ln を使うので、元の PATH を後ろに残す
        let path = format!(
            "{}:{}",
            self.fake_bin.display(),
            std::env::var("PATH").unwrap()
        );
        let log = self.prj.root.join("uv.log");
        let src = self.prj.root.join("src");
        let mut vars = vec![
            ("PATH", path.as_str()),
            ("FAKE_LOG", log.to_str().unwrap()),
            ("FAKE_SRC", src.to_str().unwrap()),
        ];
        vars.extend_from_slice(extra);
        let cli = cli_env(&self.prj.root, &vars, self.s3.sdk());
        let mut sink = Recorded::default();
        match run(&cli, parsed.command, &mut sink).await {
            Ok(()) => Ok(sink.stderr() + &sink.stdout()),
            Err(e) => Err(format!("{e:#}")),
        }
    }

    async fn ok(&self, args: &[&str]) -> String {
        match self.run(args, &[]).await {
            Ok(out) => out,
            Err(error) => panic!("{args:?} が失敗した:\n{error}"),
        }
    }

    async fn fail(&self, args: &[&str], extra: &[(&str, &str)], needle: &str) {
        match self.run(args, extra).await {
            Ok(out) => panic!("{args:?} が成功した:\n{out}"),
            Err(error) => assert!(error.contains(needle), "{needle:?} が無い:\n{error}"),
        }
    }
}

fn set<const N: usize>(keys: [&str; N]) -> BTreeSet<String> {
    keys.iter().map(|key| key.to_string()).collect()
}

const DEPLOYSTATIC: [&str; 3] = ["deploystatic", "--stage", "dev"];

#[tokio::test(flavor = "multi_thread")]
async fn test_deploystatic_collects_and_syncs() {
    let dj = Django::new();
    let out = dj.ok(&DEPLOYSTATIC).await;
    let build = dj.build();
    let log = dj.log();
    assert!(
        log.contains("args: run python manage.py collectstatic --noinput\n"),
        "{log}"
    );
    // cwd は django の project_dir (pocket.toml からの相対)
    let cwd = format!("cwd: {}\n", dj.prj.root.join("app").display());
    assert!(log.contains(&cwd), "{log}");
    assert!(
        log.contains("backend: django.contrib.staticfiles.storage.StaticFilesStorage\n"),
        "{log}"
    );
    for message in [
        format!("collectstatic to {}...", build.display()),
        format!("Bucket: {BUCKET}"),
        "Location: static".to_string(),
    ] {
        assert!(out.contains(&message), "{message}:\n{out}");
    }
    assert_eq!(dj.keys(), set(["static/b.js", "static/css/a.css"]));
    let css = dj.s3.object(BUCKET, "static/css/a.css").unwrap();
    assert_eq!(css.body, b"body {}\n");
    assert_eq!(css.content_type.as_deref(), Some("text/css"));
    // Cache-Control は付けない
    assert_eq!(css.cache_control, None);

    // 内容が同じなら上げ直さない
    dj.s3.clear_calls();
    let out = dj.ok(&DEPLOYSTATIC).await;
    let skipped = "0 ファイルをアップロードしました (skip 2 / 旧版を保持 0、prefix: static)";
    assert!(out.contains(skipped), "{out}");
    assert_eq!(dj.s3.writes(), Vec::<String>::new());

    // ローカルに無い object は --delete のときだけ消す
    dj.s3.put(BUCKET, "static/old.js", b"old");
    std::fs::write(build.join("b.js"), "console.log(2)\n").unwrap();
    let out = dj
        .ok(&["deploystatic", "--stage", "dev", "--skip-collectstatic"])
        .await;
    assert!(
        out.contains("1 ファイルをアップロードしました (skip 1 / 旧版を保持 1"),
        "{out}"
    );
    assert_eq!(dj.s3.body(BUCKET, "static/b.js"), b"console.log(2)\n");
    assert_eq!(dj.s3.writes(), [format!("PutObject {BUCKET}/static/b.js")]);
    assert!(dj.keys().contains("static/old.js"));
    dj.s3.clear_calls();
    let out = dj
        .ok(&[
            "deploystatic",
            "--stage",
            "dev",
            "--skip-collectstatic",
            "--delete",
        ])
        .await;
    assert!(
        out.contains(&format!("削除: s3://{BUCKET}/static/old.js")),
        "{out}"
    );
    assert_eq!(
        dj.s3.writes(),
        [format!("DeleteObject {BUCKET}/static/old.js")]
    );
    assert_eq!(dj.keys(), set(["static/b.js", "static/css/a.css"]));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_deploystatic_delete_refuses_empty_output() {
    let dj = Django::new();
    dj.ok(&DEPLOYSTATIC).await;
    std::fs::remove_dir_all(dj.build()).unwrap();
    std::fs::create_dir(dj.build()).unwrap();
    dj.s3.clear_calls();
    dj.fail(
        &[
            "deploystatic",
            "--stage",
            "dev",
            "--skip-collectstatic",
            "--delete",
        ],
        &[],
        "ファイルがありません。S3 の object を消さずに止めます",
    )
    .await;
    assert_eq!(dj.keys(), set(["static/b.js", "static/css/a.css"]));
    assert_eq!(dj.s3.writes(), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn test_deploystatic_link_uploads_symlink_targets() {
    let dj = Django::new();
    let build = dj.build();
    std::fs::create_dir_all(&build).unwrap();
    std::fs::write(build.join("stale.txt"), "from a previous build").unwrap();
    dj.ok(&["deploystatic", "--stage", "dev", "--link"]).await;
    assert!(dj.log().contains("--link"), "{}", dj.log());
    // link のときは出力先を作り直す (前回の実体が残らない)
    assert!(!build.join("stale.txt").exists());
    assert!(build.join("b.js").is_symlink());
    // symlink は指す先の内容で上がる
    assert_eq!(dj.s3.body(BUCKET, "static/b.js"), b"console.log(1)\n");
    assert_eq!(dj.keys(), set(["static/b.js", "static/css/a.css"]));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_deploystatic_stops_on_collectstatic_failure() {
    let dj = Django::new();
    dj.fail(
        &DEPLOYSTATIC,
        &[("FAKE_FAIL", "3")],
        "returned non-zero exit status 3.",
    )
    .await;
    assert_eq!(dj.s3.all_calls(), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn test_deploystatic_refuses_existing_override() {
    let dj = Django::new();
    dj.fail(
        &DEPLOYSTATIC,
        &[("POCKET_STATICFILES_BACKEND_OVERRIDE", "x")],
        "POCKET_STATICFILES_BACKEND_OVERRIDE is already set",
    )
    .await;
    // collectstatic を起動していない
    assert!(!dj.prj.root.join("uv.log").exists());
    assert_eq!(dj.s3.all_calls(), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn test_storage_upload_syncs_filesystem_to_s3() {
    let dj = Django::new();
    dj.prj.write("data/media/a.txt", "a");
    dj.prj.write("data/media/.hidden", "h");
    dj.prj.write("data/media/sub/b.txt", "b");
    dj.prj.write("data/media/sub/.git/x", "x");
    let upload = |extra: &[&'static str]| -> Vec<&'static str> {
        let mut args = vec!["storage", "upload", "media", "--stage", "dev"];
        args.extend_from_slice(extra);
        args
    };

    let out = dj.ok(&upload(&["--dryrun"])).await;
    assert!(
        out.contains(&format!("data/media -> s3://{BUCKET}/media")),
        "{out}"
    );
    assert!(
        out.contains(&format!("(dryrun) アップロード: s3://{BUCKET}/media/a.txt")),
        "{out}"
    );
    assert_eq!(dj.s3.writes(), Vec::<String>::new());

    dj.ok(&upload(&[])).await;
    // `.` で始まる要素を含む path は上げない
    assert_eq!(dj.keys(), set(["media/a.txt", "media/sub/b.txt"]));
    assert_eq!(dj.s3.body(BUCKET, "media/sub/b.txt"), b"b");

    // --delete はローカルに無い key を消すが、除外した key は消さない
    dj.s3.put(BUCKET, "media/.keep", b"");
    dj.s3.put(BUCKET, "media/stale.txt", b"");
    dj.s3.clear_calls();
    let out = dj.ok(&upload(&["--delete", "--dryrun"])).await;
    assert!(
        out.contains(&format!("(dryrun) 削除: s3://{BUCKET}/media/stale.txt")),
        "{out}"
    );
    assert_eq!(dj.s3.writes(), Vec::<String>::new());
    dj.ok(&upload(&["--delete"])).await;
    assert_eq!(
        dj.s3.writes(),
        [format!("DeleteObject {BUCKET}/media/stale.txt")]
    );
    assert_eq!(
        dj.keys(),
        set(["media/.keep", "media/a.txt", "media/sub/b.txt"])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_storage_upload_checks_backends() {
    let dj = Django::new();
    dj.fail(
        &["storage", "upload", "default", "--stage", "dev"],
        &[],
        "Upload to only support S3Boto3Storage",
    )
    .await;
    assert_eq!(dj.s3.all_calls(), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn test_deploystatic_refuses_object_hash() {
    let toml = include_str!("../../../../tests/data/toml/cloudfront_object_hash_no_domain.toml");
    let prj = Project::new(toml);
    let s3 = FakeS3::new();
    // lambda route があるので、context の読み込みが shared store の ARN を引く
    let secrets = FakeSecrets::new();
    let secret_rules = secrets.rules();
    let cli = prj.cli(s3.sdk_with(&secret_rules.iter().collect::<Vec<_>>()));
    let args = Args::try_parse_from(["django", "deploystatic", "--stage", "dev"]).unwrap();
    let error = run(&cli, args.command, &mut Recorded::default())
        .await
        .unwrap_err();
    assert_eq!(
        format!("{error:#}"),
        "staticfiles is object_hash: deploystatic does not support it. \
         Publish with `pocket static publish --stage dev`."
    );
    assert_eq!(s3.all_calls(), Vec::<String>::new());
}
