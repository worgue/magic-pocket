//! `pocket static` を、project dir (一時ディレクトリ) と S3 の fake ([`FakeS3`]) に対して
//! 入口 ([`run`]) から通すテスト。S3 の key 集合・本文・metadata・map 本文・release 表・
//! current・エラー文・出力の要旨を明示の値で確かめる。

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::process::Command;

use base64::Engine as _;
use clap::Parser;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::*;
use crate::mapfile::StaticMap;
use crate::status::sink::{Recorded, Stream};
use crate::testing::cli_env;
use crate::testing::s3::FakeS3;

const STAGE: &str = "dev";
const BUCKET: &str = "e2e-static";
const META: &str = ".pocket/static/web/static/";
const CURRENT: &str = ".pocket/static/web/static/current";
const IMMUTABLE: &str = "public, max-age=31536000, immutable";
const CHUNK_KEY: &str = "static/app/_app/chunk-abc.js";
const V2_MAP: &str = "maps/v2.map";
const RIVAL_CURRENT: &[u8] = br#"{"version": 1, "release": "ffffffffffffffff"}"#;
const CONFLICT: &str = "別の publish / switch が同じ route の current を更新しました";

const DEFAULT_SOURCES: &str = r#"    { name = "data", dir = "data", exclude = ["*.tmp"] },
    { name = "code", dir = "build", hashed = false, prefix = "app/" },"#;

fn sha(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

/// `data/img/a.jpg` (source `data`、hashed) の内容が `data` のときの key
fn a_key(data: &[u8]) -> String {
    format!("static/img/a.{}.jpg", &sha(data)[..16])
}

fn b_key() -> String {
    format!("static/b.{}.txt", &sha(b"B")[..16])
}

fn set<const N: usize>(keys: [&str; N]) -> BTreeSet<String> {
    keys.iter().map(|key| key.to_string()).collect()
}

fn toml(sources: &str) -> String {
    format!(
        r#"[general]
region = "{region}"
project_name = "e2e"
stages = ["dev"]

[s3]
bucket_name_format = "{BUCKET}"

[cloudfront.web]
domain = "cdn.example.com"

[[cloudfront.web.routes]]
is_default = true
is_spa = true
origin_path = "/spa"

[[cloudfront.web.routes]]
path_pattern = "/static/*"
ref = "static"
versioning = "object_hash"
sources = [
{sources}
]
"#,
        region = crate::testing::REGION,
    )
}

#[derive(Parser)]
#[command(name = "static")]
struct Args {
    #[command(subcommand)]
    command: StaticCommand,
}

/// 1 回の実行の出力
struct Out {
    stdout: String,
    stderr: String,
}

impl Out {
    fn new(sink: Recorded) -> Self {
        let lines = |wanted: Stream| {
            sink.0
                .iter()
                .filter(|(stream, _, _)| *stream == wanted)
                .map(|(_, _, text)| format!("{text}\n"))
                .collect::<String>()
        };
        Self {
            stdout: lines(Stream::Stdout),
            stderr: lines(Stream::Stderr),
        }
    }

    /// publish の要約行の件数 (upload / copy / skip / 照合)
    fn counts(&self) -> [usize; 4] {
        let line = self
            .stderr
            .lines()
            .find(|line| line.contains("を公開しました ("))
            .unwrap_or_else(|| panic!("要約行が無い:\n{}", self.stderr));
        let inner = line.rsplit_once('(').expect("(").1.trim_end_matches(')');
        let parts: Vec<(&str, usize)> = inner
            .split(", ")
            .map(|part| {
                let (label, count) = part.rsplit_once(' ').expect("label count");
                (label, count.parse().expect("件数"))
            })
            .collect();
        let labels: Vec<&str> = parts.iter().map(|(label, _)| *label).collect();
        assert_eq!(labels, ["upload", "copy", "skip", "照合"], "{line}");
        [parts[0].1, parts[1].1, parts[2].1, parts[3].1]
    }

    /// `marker` (「を公開しました」「を上げました」) の行の release id
    fn release_before(&self, marker: &str) -> String {
        let line = self
            .stderr
            .lines()
            .find(|line| line.contains(marker))
            .unwrap_or_else(|| panic!("{marker} の行が無い:\n{}", self.stderr));
        let before = line.split(marker).next().expect("前半").trim_end();
        before
            .rsplit_once("release ")
            .expect("release")
            .1
            .to_string()
    }
}

/// object_hash route を 1 つ持つ project dir と、その bucket
struct Project {
    _dir: tempfile::TempDir,
    root: PathBuf,
    s3: FakeS3,
    /// 確認に聞かれた文言
    asked: RefCell<Vec<String>>,
    /// 確認への答え
    answer: Cell<bool>,
}

impl Project {
    fn new(sources: &str) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        // macOS の /var → /private/var のような symlink を解いておく (git の出力と揃える)
        let root = dir.path().canonicalize().expect("canonicalize").join("prj");
        std::fs::create_dir(&root).expect("mkdir");
        std::fs::write(root.join("pocket.toml"), toml(sources)).expect("pocket.toml");
        let project = Self {
            _dir: dir,
            root,
            s3: FakeS3::with_bucket(BUCKET),
            asked: RefCell::new(Vec::new()),
            answer: Cell::new(false),
        };
        project.git(&["init", "-q"]);
        project.git(&["config", "user.email", "test@example.com"]);
        project.git(&["config", "user.name", "test"]);
        project.git(&["config", "commit.gpgsign", "false"]);
        project
    }

    /// 既定の sources と 4 つのファイル (1 つは exclude される) を持つ project
    fn standard() -> Self {
        let project = Self::new(DEFAULT_SOURCES);
        project.write("data/img/a.jpg", b"A");
        project.write("data/b.txt", b"B");
        project.write("data/skip.tmp", b"T");
        project.write("build/_app/chunk-abc.js", b"V");
        project
    }

    fn git(&self, args: &[&str]) {
        let output = Command::new("git")
            .args(args)
            .current_dir(&self.root)
            .output()
            .expect("git");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn commit_map(&self) {
        self.git(&["add", "pocket_static"]);
        self.git(&["commit", "-q", "-m", "map"]);
    }

    fn write(&self, rel: &str, data: &[u8]) {
        let path = self.root.join(rel);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, data).expect("write");
    }

    fn map_file(&self) -> PathBuf {
        self.root.join("pocket_static/web-static.map")
    }

    fn static_map(&self) -> StaticMap {
        map_at(&self.map_file())
    }

    /// `cwd` で `pocket static <args>` を実行する。失敗は、エラー文 (`{e:#}`。引数の誤りは
    /// clap の文) に、それまでの stderr を足した文字列で返す
    async fn run_in(&self, cwd: &Path, args: &[&str]) -> Result<Out, String> {
        let argv = std::iter::once("static").chain(args.iter().copied());
        let parsed = Args::try_parse_from(argv).map_err(|e| e.to_string())?;
        let cli = cli_env(cwd, &[], self.s3.sdk());
        let mut sink = Recorded::default();
        let confirm = |text: &str| {
            self.asked.borrow_mut().push(text.to_string());
            Ok(self.answer.get())
        };
        let result = run(&cli, parsed.command, &mut sink, &confirm).await;
        let out = Out::new(sink);
        match result {
            Ok(()) => Ok(out),
            Err(e) => Err(format!("Error: {e:#}\n{}", out.stderr)),
        }
    }

    async fn ok(&self, args: &[&str]) -> Out {
        self.ok_in(&self.root, args).await
    }

    async fn ok_in(&self, cwd: &Path, args: &[&str]) -> Out {
        match self.run_in(cwd, args).await {
            Ok(out) => out,
            Err(error) => panic!("{args:?} が失敗した:\n{error}"),
        }
    }

    /// 失敗し、エラーの出力が `needle` を含むことを確かめる
    async fn fail(&self, args: &[&str], needle: &str) -> String {
        self.fail_in(&self.root, args, needle).await
    }

    async fn fail_in(&self, cwd: &Path, args: &[&str], needle: &str) -> String {
        match self.run_in(cwd, args).await {
            Ok(out) => panic!("{args:?} が成功した:\n{}", out.stderr),
            Err(error) => {
                assert!(error.contains(needle), "{needle:?} が無い:\n{error}");
                error
            }
        }
    }

    // --- S3 の観測 ---

    fn keys(&self) -> BTreeSet<String> {
        self.s3.keys(BUCKET)
    }

    fn content_keys(&self) -> BTreeSet<String> {
        self.keys()
            .into_iter()
            .filter(|key| !key.starts_with(META))
            .collect()
    }

    fn body(&self, key: &str) -> Vec<u8> {
        self.s3.body(BUCKET, key)
    }

    fn current(&self) -> Option<Value> {
        let object = self.s3.object(BUCKET, CURRENT)?;
        Some(serde_json::from_slice(&object.body).expect("current の JSON"))
    }

    fn current_release(&self) -> String {
        self.current().expect("current")["release"]
            .as_str()
            .expect("release")
            .to_string()
    }

    /// current の本文 (書き換わっていないことの確認用)
    fn current_raw(&self) -> Vec<u8> {
        self.body(CURRENT)
    }

    /// release id → release 表 (展開済み)
    fn releases(&self) -> BTreeMap<String, Value> {
        let prefix = format!("{META}releases/");
        self.keys()
            .iter()
            .filter_map(|key| {
                let id = key.strip_prefix(&prefix)?.strip_suffix(".json.gz")?;
                let mut text = String::new();
                flate2::read::GzDecoder::new(self.body(key).as_slice())
                    .read_to_string(&mut text)
                    .expect("gzip");
                Some((id.to_string(), serde_json::from_str(&text).expect("JSON")))
            })
            .collect()
    }

    /// pocket が上げた object の本文・Cache-Control・checksum (本文の SHA-256) を確かめる
    fn assert_object(&self, key: &str, body: &[u8], cache_control: &str) {
        let object = self
            .s3
            .object(BUCKET, key)
            .unwrap_or_else(|| panic!("{key} が無い"));
        assert_eq!(object.body, body, "{key}");
        assert_eq!(
            object.cache_control.as_deref(),
            Some(cache_control),
            "{key}"
        );
        let checksum = base64::engine::general_purpose::STANDARD.encode(Sha256::digest(body));
        assert_eq!(object.checksum_sha256, Some(checksum), "{key}");
    }

    /// current への PutObject の記録 (条件つき)
    fn current_puts(&self) -> Vec<String> {
        self.s3
            .calls("PutObject")
            .into_iter()
            .filter(|target| target.starts_with(&format!("{BUCKET}/{CURRENT}")))
            .collect()
    }

    /// 次に current への PutObject が届いた時点で、先に別の本文を current に書く
    /// (並行する publish / switch が、こちらが current を読んだ後・書く前に切り替えた状態)
    fn rival_writes_current_before_put(&self) {
        self.s3.before_next("PutObject", Some(CURRENT), |state| {
            state.put(BUCKET, CURRENT, RIVAL_CURRENT)
        });
    }
}

fn map_at(path: &Path) -> StaticMap {
    StaticMap::loads(&std::fs::read_to_string(path).expect("map")).expect("map の形式")
}

fn publish_args<'a>(extra: &[&'a str]) -> Vec<&'a str> {
    let mut args = vec!["publish", "--stage", STAGE];
    args.extend_from_slice(extra);
    args
}

/// release A (current) と、`--no-switch` で上げた release B (`maps/v2.map`) がある状態
async fn two_releases() -> (Project, String, String) {
    let prj = Project::standard();
    prj.ok(&publish_args(&["--hash-generate"])).await;
    let release_a = prj.static_map().release_id();
    prj.write("data/img/a.jpg", b"A2");
    prj.ok(&publish_args(&[
        "--map",
        V2_MAP,
        "--hash-generate",
        "--no-switch",
    ]))
    .await;
    let release_b = map_at(&prj.root.join(V2_MAP)).release_id();
    assert_ne!(release_a, release_b);
    (prj, release_a, release_b)
}

#[tokio::test(flavor = "multi_thread")]
async fn test_hash_generate_writes_map() {
    let prj = Project::standard();
    prj.ok(&["hash", "generate", "--stage", STAGE]).await;
    let static_map = prj.static_map();
    assert_eq!(static_map.route, "web/static");
    assert_eq!(
        static_map.entries.keys().collect::<Vec<_>>(),
        ["app/_app/chunk-abc.js", "b.txt", "img/a.jpg"]
    );
    let a = &static_map.entries["img/a.jpg"];
    assert_eq!(
        (a.sha256.as_str(), a.source.as_str(), a.hashed),
        (sha(b"A").as_str(), "data", true)
    );
    let chunk = &static_map.entries["app/_app/chunk-abc.js"];
    assert_eq!(
        (chunk.sha256.as_str(), chunk.source.as_str(), chunk.hashed),
        (sha(b"V").as_str(), "code", false)
    );
    // hash generate は S3 に触らない
    assert_eq!(prj.s3.all_calls(), Vec::<String>::new());
    assert_eq!(prj.keys(), set([]));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_first_publish() {
    let prj = Project::standard();
    let out = prj.ok(&publish_args(&["--hash-generate"])).await;
    assert_eq!(out.counts(), [3, 0, 0, 0]);
    let release_id = prj.static_map().release_id();
    assert_eq!(out.release_before("を公開しました"), release_id);
    assert_eq!(prj.content_keys(), set([&a_key(b"A"), &b_key(), CHUNK_KEY]));
    prj.assert_object(&a_key(b"A"), b"A", IMMUTABLE);
    prj.assert_object(&b_key(), b"B", IMMUTABLE);
    prj.assert_object(CHUNK_KEY, b"V", IMMUTABLE);
    assert_eq!(
        prj.s3
            .object(BUCKET, &a_key(b"A"))
            .unwrap()
            .content_type
            .as_deref(),
        Some("image/jpeg")
    );
    // object は、既にある key を上書きしない条件 (If-None-Match) で上げる
    let content_puts: Vec<String> = prj
        .s3
        .calls("PutObject")
        .into_iter()
        .filter(|target| target.starts_with(&format!("{BUCKET}/static/")))
        .collect();
    assert_eq!(content_puts.len(), 3);
    assert!(
        content_puts
            .iter()
            .all(|put| put.ends_with(" [If-None-Match]")),
        "{content_puts:?}"
    );
    // current は map 本文の sha256 と release を指す
    let current = prj.current().expect("current");
    assert_eq!(current["release"], json!(release_id));
    assert_eq!(
        current["map_sha256"],
        json!(sha(&std::fs::read(prj.map_file()).unwrap()))
    );
    assert_eq!(
        current.as_object().unwrap().keys().collect::<Vec<_>>(),
        ["map_sha256", "published_at", "release", "version"]
    );
    assert_eq!(
        prj.current_puts(),
        [format!("{BUCKET}/{CURRENT} [If-None-Match]")]
    );
    // release 表は論理 path → key prefix 配下の key (runtime の resolver が読む)
    let expected = json!({
        "version": 1,
        "release": release_id,
        "route": "web/static",
        "entries": {
            "app/_app/chunk-abc.js": CHUNK_KEY.trim_start_matches("static/"),
            "b.txt": b_key().trim_start_matches("static/"),
            "img/a.jpg": a_key(b"A").trim_start_matches("static/"),
        },
    });
    assert_eq!(
        prj.releases(),
        BTreeMap::from([(release_id.clone(), expected)])
    );
    let table = prj
        .s3
        .object(BUCKET, &format!("{META}releases/{release_id}.json.gz"))
        .unwrap();
    assert_eq!(table.content_type.as_deref(), Some("application/json"));
    assert_eq!(table.content_encoding.as_deref(), Some("gzip"));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_republish_without_change_uploads_nothing() {
    let prj = Project::standard();
    prj.ok(&publish_args(&["--hash-generate"])).await;
    let keys_before = prj.keys();
    prj.s3.clear_calls();
    let out = prj.ok(&publish_args(&["--allow-dirty"])).await;
    // hashed は skip、plain (chunk-abc.js) は内容を照合する
    assert_eq!(out.counts(), [0, 0, 2, 1]);
    assert_eq!(prj.keys(), keys_before);
    // object は上げ直さない。書くのは release 表 (既にあるので 412) と current だけ
    let release_id = prj.static_map().release_id();
    assert_eq!(
        prj.s3.writes(),
        [
            format!("PutObject {BUCKET}/{META}releases/{release_id}.json.gz [If-None-Match]"),
            format!("PutObject {BUCKET}/{CURRENT} [If-Match]"),
        ]
    );
    assert_eq!(
        prj.s3
            .calls("HeadObject")
            .iter()
            .filter(|key| key.ends_with(CHUNK_KEY))
            .count(),
        1
    );
}

/// 一覧が複数の page に分かれても、既にある key を全部見つける
#[tokio::test(flavor = "multi_thread")]
async fn test_republish_reads_all_pages_of_the_listing() {
    let prj = Project::standard();
    prj.ok(&publish_args(&["--hash-generate"])).await;
    prj.s3.set_page_size(1);
    prj.s3.clear_calls();
    let out = prj.ok(&publish_args(&["--allow-dirty"])).await;
    assert_eq!(out.counts(), [0, 0, 2, 1]);
    // key prefix の下の 3 件を 1 件ずつ読む
    assert_eq!(
        prj.s3.calls("ListObjectsV2"),
        vec![format!("{BUCKET}/static/"); 3]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_replace_one_file_uploads_only_that_key() {
    let prj = Project::standard();
    prj.ok(&publish_args(&["--hash-generate"])).await;
    let first_release = prj.static_map().release_id();
    prj.write("data/img/a.jpg", b"A2");
    prj.s3.clear_calls();
    let out = prj.ok(&publish_args(&["--hash-generate"])).await;
    assert_eq!(out.counts(), [1, 0, 1, 1]);
    assert_eq!(
        prj.content_keys(),
        set([&a_key(b"A"), &a_key(b"A2"), &b_key(), CHUNK_KEY])
    );
    prj.assert_object(&a_key(b"A"), b"A", IMMUTABLE); // 旧版は残す
    prj.assert_object(&a_key(b"A2"), b"A2", IMMUTABLE);
    let second_release = prj.static_map().release_id();
    assert_ne!(second_release, first_release);
    assert_eq!(prj.current_release(), second_release);
    assert_eq!(
        prj.releases().into_keys().collect::<BTreeSet<_>>(),
        set([&first_release, &second_release])
    );
    assert_eq!(
        prj.s3.writes(),
        [
            format!("PutObject {BUCKET}/{} [If-None-Match]", a_key(b"A2")),
            format!("PutObject {BUCKET}/{META}releases/{second_release}.json.gz [If-None-Match]"),
            format!("PutObject {BUCKET}/{CURRENT} [If-Match]"),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_verify_mode_rejects_local_change() {
    let prj = Project::standard();
    prj.ok(&publish_args(&["--hash-generate"])).await;
    prj.commit_map();
    let before = prj.current_raw();
    let keys_before = prj.keys();
    prj.write("data/img/a.jpg", b"A2");
    prj.s3.clear_calls();
    prj.fail(&publish_args(&[]), "map と違う: img/a.jpg").await;
    // 照合で止まったら current も S3 も動かない
    assert_eq!(prj.current_raw(), before);
    assert_eq!(prj.keys(), keys_before);
    assert_eq!(prj.s3.writes(), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn test_verify_mode_rejects_untracked_or_dirty_map() {
    let prj = Project::standard();
    prj.ok(&publish_args(&["--hash-generate"])).await;
    prj.fail(&publish_args(&[]), "untracked").await;
    prj.commit_map();
    prj.ok(&publish_args(&[])).await; // commit 済みなら通る
    let committed = std::fs::read_to_string(prj.map_file()).unwrap();
    let extra = format!("{committed}extra.txt\t{}\tdata\tH\n", "c".repeat(64));
    std::fs::write(prj.map_file(), extra).unwrap();
    prj.fail(&publish_args(&[]), "commit 済みの内容と違います")
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_verify_mode_outside_git_continues() {
    let prj = Project::standard();
    std::fs::remove_dir_all(prj.root.join(".git")).unwrap();
    prj.ok(&publish_args(&["--hash-generate"])).await;
    let out = prj.ok(&publish_args(&[])).await;
    assert_eq!(out.counts(), [0, 0, 2, 1]);
    assert!(
        out.stderr.contains("map の commit 状態を確認できません"),
        "{}",
        out.stderr
    );
    assert_eq!(prj.content_keys(), set([&a_key(b"A"), &b_key(), CHUNK_KEY]));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_missing_local_file_is_ok_when_key_exists() {
    let prj = Project::standard();
    prj.ok(&publish_args(&["--hash-generate"])).await;
    std::fs::remove_file(prj.root.join("data/img/a.jpg")).unwrap();
    let out = prj.ok(&publish_args(&["--allow-dirty"])).await;
    assert_eq!(out.counts()[0], 0);
    prj.assert_object(&a_key(b"A"), b"A", IMMUTABLE);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_missing_local_and_s3_is_error() {
    let prj = Project::standard();
    prj.ok(&publish_args(&["--hash-generate"])).await;
    let before = prj.current_raw();
    std::fs::remove_file(prj.root.join("data/img/a.jpg")).unwrap();
    prj.s3.remove(BUCKET, &a_key(b"A"));
    prj.s3.clear_calls();
    prj.fail(
        &publish_args(&["--allow-dirty"]),
        "ローカルにも S3 にも無い: img/a.jpg",
    )
    .await;
    assert_eq!(prj.current_raw(), before);
    assert_eq!(prj.s3.writes(), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn test_plain_entry_content_change_is_rejected() {
    let prj = Project::standard();
    prj.ok(&publish_args(&["--hash-generate"])).await;
    let before = prj.current_raw();
    prj.write("build/_app/chunk-abc.js", b"V2");
    prj.s3.clear_calls();
    prj.fail(&publish_args(&["--hash-generate"]), "名前も変えてください")
        .await;
    assert_eq!(prj.current_raw(), before);
    prj.assert_object(CHUNK_KEY, b"V", IMMUTABLE);
    assert_eq!(prj.s3.writes(), Vec::<String>::new());
}

/// 前回が途中で止まった状態 (一部の key だけある、current 無し) から続きを上げる
#[tokio::test(flavor = "multi_thread")]
async fn test_resume_after_partial_upload() {
    let prj = Project::standard();
    prj.s3.put(BUCKET, &b_key(), b"B");
    prj.s3.put(BUCKET, CHUNK_KEY, b"V");
    let out = prj.ok(&publish_args(&["--hash-generate"])).await;
    // 上げ終わった b.txt は skip、plain の chunk は照合 (checksum が無いので ETag)、
    // 残りの img/a.jpg だけ upload
    assert_eq!(out.counts(), [1, 0, 1, 1]);
    assert_eq!(prj.content_keys(), set([&a_key(b"A"), &b_key(), CHUNK_KEY]));
    prj.assert_object(&a_key(b"A"), b"A", IMMUTABLE);
    assert_eq!(prj.current_release(), prj.static_map().release_id());
}

/// 同じ key に同じ内容が先にあれば照合して通り、違う内容ならエラー (plain entry は既定でも照合する)
#[tokio::test(flavor = "multi_thread")]
async fn test_existing_plain_key_same_content_is_verified_different_is_error() {
    let prj = Project::standard();
    prj.s3.put(BUCKET, CHUNK_KEY, b"V");
    let out = prj.ok(&publish_args(&["--hash-generate"])).await;
    assert_eq!(out.counts()[3], 1);
    let before = prj.current_raw();
    prj.write("build/_app/chunk-abc.js", b"V3");
    prj.s3.put(BUCKET, CHUNK_KEY, b"other");
    prj.fail(&publish_args(&["--hash-generate"]), "内容").await;
    assert_eq!(prj.current_raw(), before);
    assert_eq!(prj.body(CHUNK_KEY), b"other"); // 既存 key は上書きしない
}

#[tokio::test(flavor = "multi_thread")]
async fn test_verify_existing_flag_checks_hashed_keys_too() {
    let prj = Project::standard();
    prj.s3.put(BUCKET, &a_key(b"A"), b"other");
    // 既定は hashed を skip
    let out = prj.ok(&publish_args(&["--hash-generate"])).await;
    assert_eq!(out.counts(), [2, 0, 1, 0]);
    prj.fail(
        &publish_args(&["--hash-generate", "--verify-existing"]),
        "内容",
    )
    .await;
    assert_eq!(prj.body(&a_key(b"A")), b"other");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_rel_key_collision_is_rejected() {
    let prj = Project::new(
        r#"    { name = "h", dir = "h" },
    { name = "p", dir = "p", hashed = false },"#,
    );
    prj.write("h/a.js", b"A");
    prj.write(&format!("p/a.{}.js", &sha(b"A")[..16]), b"other");
    prj.fail(&publish_args(&["--hash-generate"]), "両方から導かれます")
        .await;
    assert_eq!(prj.keys(), set([]));
    assert_eq!(prj.s3.writes(), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn test_logical_path_collision_between_sources_is_rejected() {
    let prj = Project::new(
        r#"    { name = "x", dir = "x" },
    { name = "y", dir = "y" },"#,
    );
    prj.write("x/a.txt", b"A");
    prj.write("y/a.txt", b"B");
    prj.fail(&publish_args(&["--hash-generate"]), "両方にあります")
        .await;
    assert_eq!(prj.keys(), set([]));
    assert_eq!(prj.s3.writes(), Vec::<String>::new());
}

/// include / exclude は gitignore 風 pattern として解釈する
#[tokio::test(flavor = "multi_thread")]
async fn test_include_exclude_patterns() {
    let prj = Project::new(
        r#"    { name = "d", dir = "d", exclude = ["*.tmp", "!keep.tmp", "/root.txt", "deep/", "build"] },
    { name = "i", dir = "i", prefix = "i/", include = ["sub/**", "*.md"], exclude = ["*.tmp", "sub/x/"] },"#,
    );
    for rel in [
        "d/a.tmp",
        "d/a.txt",
        "d/root.txt",
        "d/sub/root.txt",
        "d/sub/b.tmp",
        "d/sub/keep.tmp",
        "d/sub/deep/c.txt",
        "d/build/x.js",
        "d/nested/build/y.js",
        "d/写真 1.jpg",
        "i/top.md",
        "i/top.txt",
        "i/sub/a.txt",
        "i/sub/a.tmp",
        "i/sub/x/hidden.txt",
        "i/other/b.md",
        "i/other/c.txt",
    ] {
        prj.write(rel, rel.as_bytes());
    }
    prj.ok(&["hash", "generate", "--stage", STAGE]).await;
    assert_eq!(
        prj.static_map().entries.keys().collect::<Vec<_>>(),
        [
            "a.txt",
            "i/other/b.md",
            "i/sub/a.txt",
            "i/top.md",
            "sub/keep.tmp",
            "sub/root.txt",
            "写真 1.jpg",
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_adopt_copies_matching_flat_key() {
    let prj = Project::standard();
    prj.s3.put(BUCKET, "static/img/a.jpg", b"A");
    prj.s3.put(BUCKET, "static/b.txt", b"stale");
    let out = prj
        .ok(&["adopt", "--stage", STAGE, "--hash-generate"])
        .await;
    // 内容が一致する平置き key は copy、違う / 無いものは upload
    assert_eq!(out.counts(), [2, 1, 0, 0]);
    assert_eq!(
        prj.content_keys(),
        set([
            "static/img/a.jpg", // 平置きは消さない
            "static/b.txt",
            &a_key(b"A"),
            &b_key(),
            CHUNK_KEY,
        ])
    );
    prj.assert_object(&a_key(b"A"), b"A", IMMUTABLE);
    prj.assert_object(&b_key(), b"B", IMMUTABLE);
    assert_eq!(prj.body("static/b.txt"), b"stale");
    assert_eq!(prj.current_release(), prj.static_map().release_id());
    // copy したのは a.jpg だけ (Content-Type は copy でも付け直す)
    assert_eq!(
        prj.s3.calls("CopyObject"),
        [format!("{BUCKET}/{}", a_key(b"A"))]
    );
    assert_eq!(
        prj.s3
            .object(BUCKET, &a_key(b"A"))
            .unwrap()
            .content_type
            .as_deref(),
        Some("image/jpeg")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_purge_deletes_only_release_referenced_keys() {
    let prj = Project::standard();
    prj.ok(&publish_args(&["--hash-generate"])).await;
    prj.write("data/img/a.jpg", b"A2");
    prj.ok(&publish_args(&["--hash-generate"])).await;
    prj.s3.put(BUCKET, "static/unrelated.txt", b"keep");
    let keys_before = prj.keys();
    let meta = |prj: &Project| -> BTreeMap<String, Vec<u8>> {
        prj.keys()
            .into_iter()
            .filter(|key| key.starts_with(META))
            .map(|key| (key.clone(), prj.body(&key)))
            .collect()
    };
    let meta_before = meta(&prj);
    assert_eq!(meta_before.len(), 3); // current + release 表 2 つ
    prj.s3.clear_calls();
    // 2 release が参照する key 4 件 (a の新旧・b・chunk) が対象
    let out = prj.ok(&["purge", "--stage", STAGE, "--dry-run"]).await;
    assert!(out.stderr.contains("削除対象 4 件"), "{}", out.stderr);
    assert_eq!(prj.keys(), keys_before);
    // 確認に No と答えたら消さない
    prj.fail(&["purge", "--stage", STAGE], "Aborted!").await;
    assert_eq!(*prj.asked.borrow(), ["上記 4 件を削除しますか？"]);
    assert_eq!(prj.keys(), keys_before);
    assert_eq!(prj.s3.writes(), Vec::<String>::new());
    // -y は聞かずに消す
    let out = prj.ok(&["purge", "--stage", STAGE, "-y"]).await;
    assert!(out.stderr.contains("4 件を削除しました"), "{}", out.stderr);
    assert_eq!(prj.asked.borrow().len(), 1);
    assert_eq!(prj.content_keys(), set(["static/unrelated.txt"]));
    let mut deleted = [a_key(b"A"), a_key(b"A2"), b_key(), CHUNK_KEY.to_string()];
    deleted.sort();
    assert_eq!(
        prj.s3.writes(),
        [format!("DeleteObjects {BUCKET}/{}", deleted.join(","))]
    );
    // current と release 表は本文ごと残す
    assert_eq!(meta(&prj), meta_before);
    // purge → publish で同じ key に戻る
    let out = prj.ok(&publish_args(&["--allow-dirty"])).await;
    assert_eq!(out.counts()[0], 3);
    assert_eq!(
        prj.content_keys(),
        set(["static/unrelated.txt", &a_key(b"A2"), &b_key(), CHUNK_KEY])
    );
    prj.assert_object(&a_key(b"A2"), b"A2", IMMUTABLE);
}

/// 確認に Yes と答えたら消す
#[tokio::test(flavor = "multi_thread")]
async fn test_purge_deletes_after_confirmation() {
    let prj = Project::standard();
    prj.ok(&publish_args(&["--hash-generate"])).await;
    prj.answer.set(true);
    prj.ok(&["purge", "--stage", STAGE]).await;
    assert_eq!(*prj.asked.borrow(), ["上記 3 件を削除しますか？"]);
    assert_eq!(prj.content_keys(), set([]));
}

fn status_json(out: &Out) -> Value {
    let mut report: Value = serde_json::from_str(&out.stdout).expect("status の JSON");
    report.as_object_mut().unwrap().remove("published_at");
    report
}

#[tokio::test(flavor = "multi_thread")]
async fn test_status_report() {
    let prj = Project::standard();
    let map = prj.map_file().display().to_string();
    let base = |extra: Value| {
        let mut report = json!({
            "route": "web/static",
            "bucket": BUCKET,
            "key_prefix": "static/",
            "map": map,
        });
        report
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        report
    };
    let out = prj.ok(&["status", "--stage", STAGE]).await;
    assert!(
        out.stderr.contains("まだ publish されていません"),
        "{}",
        out.stderr
    );
    assert_eq!(status_json(&out), base(json!({"in_sync": false})));
    prj.ok(&publish_args(&["--hash-generate"])).await;
    let release_id = prj.static_map().release_id();
    prj.s3.clear_calls();
    let out = prj.ok(&["status", "--stage", STAGE]).await;
    assert!(
        out.stderr.contains("current は map と一致しています"),
        "{}",
        out.stderr
    );
    assert_eq!(
        status_json(&out),
        base(json!({
            "map_release": release_id,
            "map_entries": 3,
            "current_release": release_id,
            "in_sync": true,
        }))
    );
    assert_eq!(prj.s3.writes(), Vec::<String>::new()); // status は書かない
    prj.write("data/img/a.jpg", b"A2");
    prj.ok(&["hash", "generate", "--stage", STAGE]).await;
    let new_release = prj.static_map().release_id();
    let out = prj.ok(&["status", "--stage", STAGE]).await;
    assert!(
        out.stderr.contains(&format!(
            "current ({release_id}) と map ({new_release}) が違います"
        )),
        "{}",
        out.stderr
    );
    assert_eq!(
        status_json(&out),
        base(json!({
            "map_release": new_release,
            "map_entries": 3,
            "current_release": release_id,
            "in_sync": false,
        }))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_map_from_other_route_is_rejected() {
    let prj = Project::standard();
    prj.ok(&publish_args(&["--hash-generate"])).await;
    let text = std::fs::read_to_string(prj.map_file()).unwrap();
    std::fs::write(
        prj.map_file(),
        text.replace("# route: web/static", "# route: web/other"),
    )
    .unwrap();
    prj.fail(&publish_args(&["--allow-dirty"]), "route web/other の map")
        .await;
}

/// `--name` / `--route` の絞り込み (stage を環境変数から読む経路は、バイナリを実行する
/// pytest が見る)
#[tokio::test(flavor = "multi_thread")]
async fn test_target_selection() {
    let prj = Project::standard();
    prj.ok(&[
        "status", "--stage", STAGE, "--name", "web", "--route", "static",
    ])
    .await;
    prj.ok(&["status", "--stage", STAGE, "--route", "/static/*"])
        .await;
    prj.fail(
        &["status", "--stage", STAGE, "--name", "nope"],
        "cloudfront 'nope' is not configured",
    )
    .await;
    prj.fail(
        &["status", "--stage", STAGE, "--route", "nope"],
        "route がありません (route nope)",
    )
    .await;
}

// --- release を先に上げて、後から切り替える (--map / --no-switch / switch) ---

#[tokio::test(flavor = "multi_thread")]
async fn test_no_switch_first_publish_leaves_current_absent() {
    let prj = Project::standard();
    let out = prj
        .ok(&publish_args(&["--hash-generate", "--no-switch"]))
        .await;
    let release_id = prj.static_map().release_id();
    assert_eq!(out.release_before("を上げました (upload"), release_id);
    assert!(
        out.stderr.contains("current は切り替えていません"),
        "{}",
        out.stderr
    );
    assert_eq!(prj.current(), None);
    assert_eq!(prj.releases().into_keys().collect::<Vec<_>>(), [release_id]);
    assert_eq!(prj.content_keys(), set([&a_key(b"A"), &b_key(), CHUNK_KEY]));
    // 切り替えない publish は current を読まず・書かない
    assert!(prj
        .s3
        .all_calls()
        .iter()
        .all(|call| !call.contains(CURRENT)));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_no_switch_with_map_keeps_current_and_configured_map() {
    let prj = Project::standard();
    prj.ok(&publish_args(&["--hash-generate"])).await;
    let release_a = prj.static_map().release_id();
    let current_before = prj.current_raw();
    let map_before = std::fs::read(prj.map_file()).unwrap();
    prj.write("data/img/a.jpg", b"A2");
    prj.ok(&publish_args(&[
        "--map",
        V2_MAP,
        "--hash-generate",
        "--no-switch",
    ]))
    .await;
    let release_b = map_at(&prj.root.join(V2_MAP)).release_id();
    assert_eq!(prj.current_raw(), current_before); // 本文は A のまま
    assert_eq!(prj.current_release(), release_a);
    assert_eq!(
        prj.releases().into_keys().collect::<BTreeSet<_>>(),
        set([&release_a, &release_b])
    );
    assert_eq!(
        prj.releases()[&release_b]["entries"]["img/a.jpg"],
        json!(a_key(b"A2").trim_start_matches("static/"))
    );
    prj.assert_object(&a_key(b"A2"), b"A2", IMMUTABLE);
    assert_eq!(
        prj.content_keys(),
        set([&a_key(b"A"), &a_key(b"A2"), &b_key(), CHUNK_KEY])
    );
    // 設定の map は書き換えない
    assert_eq!(std::fs::read(prj.map_file()).unwrap(), map_before);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_map_option_verify_mode_checks_git_state() {
    let (prj, _, release_b) = two_releases().await;
    let current_before = prj.current_raw();
    let v2 = prj.root.join(V2_MAP);
    let args = |map: &'static str, extra: &[&'static str]| -> Vec<&'static str> {
        let mut args = vec!["publish", "--stage", STAGE, "--no-switch", "--map", map];
        args.extend_from_slice(extra);
        args
    };
    // 未 commit の map は拒否、--allow-dirty で通る
    prj.fail(&args(V2_MAP, &[]), "untracked").await;
    prj.ok(&args(V2_MAP, &["--allow-dirty"])).await;
    prj.git(&["add", "maps"]);
    prj.git(&["commit", "-q", "-m", "v2"]);
    // 下位 dir から相対 path で指定しても、同じ map の commit 状態を見る
    let sub = prj.root.join("data");
    let out = prj.ok_in(&sub, &args("../maps/v2.map", &[])).await;
    assert_eq!(out.release_before("を上げました (upload"), release_b);
    let committed = std::fs::read_to_string(&v2).unwrap();
    let extra = format!("{committed}extra.txt\t{}\tdata\tH\n", "c".repeat(64));
    std::fs::write(&v2, extra).unwrap();
    prj.fail_in(
        &sub,
        &args("../maps/v2.map", &[]),
        "commit 済みの内容と違います",
    )
    .await;
    std::fs::write(&v2, &committed).unwrap();
    std::fs::write(prj.root.join("maps/v3.map"), &committed).unwrap();
    prj.fail_in(&sub, &args("../maps/v3.map", &[]), "untracked")
        .await;
    // 別 route の map は拒否
    std::fs::write(
        &v2,
        committed.replace("# route: web/static", "# route: web/other"),
    )
    .unwrap();
    prj.fail(&args(V2_MAP, &["--allow-dirty"]), "route web/other の map")
        .await;
    assert_eq!(prj.current_raw(), current_before);
}

/// git の外にある map は、commit 状態を確かめられない旨を出して続ける
#[tokio::test(flavor = "multi_thread")]
async fn test_map_option_outside_git_continues() {
    let prj = Project::standard();
    let outside_dir = tempfile::tempdir().unwrap();
    let outside = outside_dir.path().join("outside/v1.map");
    let outside_arg = outside.to_str().unwrap();
    prj.ok(&publish_args(&["--map", outside_arg, "--hash-generate"]))
        .await;
    let out = prj.ok(&publish_args(&["--map", outside_arg])).await;
    assert!(
        out.stderr.contains("map の commit 状態を確認できません"),
        "{}",
        out.stderr
    );
    assert_eq!(prj.current_release(), map_at(&outside).release_id());
    assert!(!prj.map_file().exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn test_switch_by_map_and_by_release() {
    let (prj, release_a, release_b) = two_releases().await;
    let keys_before = prj.keys();
    prj.s3.clear_calls();
    let out = prj.ok(&["switch", "--stage", STAGE, "--map", V2_MAP]).await;
    let switched = format!("current を {release_a} → {release_b} に切り替えました");
    assert!(out.stderr.contains(&switched), "{}", out.stderr);
    let current = prj.current().expect("current");
    assert_eq!(current["release"], json!(release_b));
    assert_eq!(
        current["map_sha256"],
        json!(sha(&std::fs::read(prj.root.join(V2_MAP)).unwrap()))
    );
    assert_eq!(
        current.as_object().unwrap().keys().collect::<Vec<_>>(),
        ["map_sha256", "published_at", "release", "version"]
    );
    // release id で戻す (map が手元に無くてもよい)。map_sha256 は書かない
    let out = prj
        .ok(&["switch", "--stage", STAGE, "--release", &release_a])
        .await;
    let switched = format!("current を {release_b} → {release_a} に切り替えました");
    assert!(out.stderr.contains(&switched), "{}", out.stderr);
    let current = prj.current().expect("current");
    assert_eq!(current["release"], json!(release_a));
    assert_eq!(
        current.as_object().unwrap().keys().collect::<Vec<_>>(),
        ["published_at", "release", "version"]
    );
    // ここまでの書き込みは current の 2 回だけ (読んだ時点の ETag を条件にする)
    let put_current = format!("PutObject {BUCKET}/{CURRENT} [If-Match]");
    assert_eq!(prj.s3.writes(), [put_current.clone(), put_current]);
    // 同じ release への switch は current を書かない
    let before = prj.current_raw();
    prj.s3.clear_calls();
    let out = prj
        .ok(&["switch", "--stage", STAGE, "--release", &release_a])
        .await;
    assert!(out.stderr.contains("既に current です"), "{}", out.stderr);
    assert_eq!(prj.current_raw(), before);
    assert_eq!(prj.s3.writes(), Vec::<String>::new());
    assert_eq!(prj.keys(), keys_before); // switch は current 以外を書かない
}

#[tokio::test(flavor = "multi_thread")]
async fn test_switch_without_current_creates_it() {
    let prj = Project::standard();
    prj.ok(&publish_args(&["--hash-generate", "--no-switch"]))
        .await;
    let release_id = prj.static_map().release_id();
    let out = prj
        .ok(&["switch", "--stage", STAGE, "--release", &release_id])
        .await;
    let switched = format!("current を 無し → {release_id} に切り替えました");
    assert!(out.stderr.contains(&switched), "{}", out.stderr);
    assert_eq!(prj.current_release(), release_id);
    assert_eq!(
        prj.current_puts(),
        [format!("{BUCKET}/{CURRENT} [If-None-Match]")]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_switch_rejects_unknown_release_and_bad_arguments() {
    let (prj, _, release_b) = two_releases().await;
    let before = prj.current_raw();
    prj.s3.clear_calls();
    let zeros = "0".repeat(16);
    prj.fail(
        &["switch", "--stage", STAGE, "--release", &zeros],
        &format!("release {zeros} の release 表が S3 にありません"),
    )
    .await;
    // 上げていない map (release 表が無い) も同じ
    prj.write("data/img/a.jpg", b"A3");
    prj.ok(&["hash", "generate", "--stage", STAGE]).await;
    prj.fail(
        &[
            "switch",
            "--stage",
            STAGE,
            "--map",
            "pocket_static/web-static.map",
        ],
        "release 表が S3 にありません",
    )
    .await;
    let upper = format!("{}G", release_b.to_uppercase());
    for bad in ["xyz", upper.as_str(), &release_b[..15], "../current"] {
        prj.fail(
            &["switch", "--stage", STAGE, "--release", bad],
            "release id の形が",
        )
        .await;
    }
    prj.fail(
        &[
            "switch",
            "--stage",
            STAGE,
            "--map",
            V2_MAP,
            "--release",
            &release_b,
        ],
        "cannot be used with",
    )
    .await;
    prj.fail(&["switch", "--stage", STAGE], "--map <FILE>")
        .await;
    prj.fail(
        &["switch", "--stage", STAGE, "--map", "maps/none.map"],
        "map ファイルがありません",
    )
    .await;
    assert_eq!(prj.current_raw(), before);
    assert_eq!(prj.s3.writes(), Vec::<String>::new());
}

/// purge 後は release 表だけが残る。object の無い release へは切り替えない
#[tokio::test(flavor = "multi_thread")]
async fn test_switch_after_purge_is_rejected() {
    let (prj, release_a, release_b) = two_releases().await;
    prj.ok(&["purge", "--stage", STAGE, "-y"]).await;
    let before = prj.current_raw();
    prj.s3.clear_calls();
    // 今の current と同じ release でも、確認を飛ばして成功にしない
    let error = prj
        .fail(
            &["switch", "--stage", STAGE, "--release", &release_a],
            "参照する object が S3 にありません (3 件",
        )
        .await;
    assert!(error.contains(&a_key(b"A")), "{error}");
    prj.fail(
        &["switch", "--stage", STAGE, "--release", &release_b],
        "参照する object が S3 にありません (3 件",
    )
    .await;
    assert_eq!(prj.current_raw(), before);
    assert_eq!(prj.s3.writes(), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn test_switch_conflict_when_current_changes_concurrently() {
    let (prj, _, release_b) = two_releases().await;
    prj.s3.clear_calls();
    prj.rival_writes_current_before_put();
    prj.fail(
        &["switch", "--stage", STAGE, "--release", &release_b],
        CONFLICT,
    )
    .await;
    assert_eq!(
        prj.current_puts(),
        [format!("{BUCKET}/{CURRENT} [If-Match]")]
    );
    assert_eq!(prj.current_raw(), RIVAL_CURRENT); // 先に書いた側の current のまま
}

/// 書き込みを省く経路 (切り替え先 = 今の current) でも、並行する変更を見逃さない
#[tokio::test(flavor = "multi_thread")]
async fn test_switch_to_same_release_conflicts_when_current_changes_concurrently() {
    let (prj, release_a, _) = two_releases().await;
    prj.s3.clear_calls();
    // current を読んだ後・object の確認 (一覧) が終わる前に、並行する処理が切り替える
    prj.s3.before_next("ListObjectsV2", None, |state| {
        state.put(BUCKET, CURRENT, RIVAL_CURRENT)
    });
    let error = prj
        .fail(
            &["switch", "--stage", STAGE, "--release", &release_a],
            CONFLICT,
        )
        .await;
    assert!(!error.contains("既に current です"), "{error}");
    assert_eq!(prj.s3.calls("ListObjectsV2"), [format!("{BUCKET}/static/")]);
    assert_eq!(prj.current_puts(), Vec::<String>::new());
    assert_eq!(prj.current_raw(), RIVAL_CURRENT);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_switch_conflict_when_current_is_created_concurrently() {
    let prj = Project::standard();
    prj.rival_writes_current_before_put();
    prj.ok(&publish_args(&["--hash-generate", "--no-switch"]))
        .await;
    // 切り替えない publish は current に PUT しない (割り込みは、まだ待っている)
    assert_eq!(prj.current_puts(), Vec::<String>::new());
    assert_eq!(prj.current(), None);
    let release_id = prj.static_map().release_id();
    prj.fail(
        &["switch", "--stage", STAGE, "--release", &release_id],
        CONFLICT,
    )
    .await;
    assert_eq!(
        prj.current_puts(),
        [format!("{BUCKET}/{CURRENT} [If-None-Match]")]
    );
    assert_eq!(prj.current_raw(), RIVAL_CURRENT);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_publish_conflict_when_current_changes_concurrently() {
    let prj = Project::standard();
    prj.s3.put(BUCKET, CURRENT, b"{}");
    prj.rival_writes_current_before_put();
    prj.fail(&publish_args(&["--hash-generate"]), CONFLICT)
        .await;
    assert_eq!(
        prj.current_puts(),
        [format!("{BUCKET}/{CURRENT} [If-Match]")]
    );
    assert_eq!(prj.current_raw(), RIVAL_CURRENT);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_status_with_maps() {
    let prj = Project::standard();
    let v1 = prj.map_file().display().to_string();
    let v2 = prj.root.join(V2_MAP).display().to_string();
    let args = |extra: &[&'static str]| -> Vec<&'static str> {
        let mut args = vec![
            "status",
            "--stage",
            STAGE,
            "--map",
            "pocket_static/web-static.map",
        ];
        args.extend_from_slice(extra);
        args
    };
    let report = |extra: Value| {
        let mut report = json!({"route": "web/static", "bucket": BUCKET, "key_prefix": "static/"});
        report
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        report
    };
    prj.ok(&["hash", "generate", "--stage", STAGE]).await;
    let release_a = prj.static_map().release_id();
    let row_a =
        |current: bool| json!({"map": v1, "release": release_a, "entries": 3, "current": current});
    // current が無い
    let out = prj.ok(&args(&[])).await;
    assert!(
        out.stderr.contains("まだ publish されていません"),
        "{}",
        out.stderr
    );
    assert_eq!(
        status_json(&out),
        report(json!({"maps": [row_a(false)], "matched_map": null, "in_sync": false}))
    );
    prj.ok(&publish_args(&["--allow-dirty"])).await;
    prj.write("data/img/a.jpg", b"A2");
    prj.ok(&publish_args(&[
        "--map",
        V2_MAP,
        "--hash-generate",
        "--no-switch",
    ]))
    .await;
    let release_b = map_at(&prj.root.join(V2_MAP)).release_id();
    let row_b =
        |current: bool| json!({"map": v2, "release": release_b, "entries": 3, "current": current});
    // 一致する map がある (current = A)
    let out = prj.ok(&args(&["--map", V2_MAP])).await;
    assert!(
        out.stderr
            .contains(&format!("current は {v1} と一致しています")),
        "{}",
        out.stderr
    );
    assert_eq!(
        status_json(&out),
        report(json!({
            "maps": [row_a(true), row_b(false)],
            "current_release": release_a,
            "matched_map": v1,
            "in_sync": true,
        }))
    );
    prj.ok(&["switch", "--stage", STAGE, "--map", V2_MAP]).await;
    let out = prj.ok(&args(&["--map", V2_MAP])).await;
    assert_eq!(status_json(&out)["matched_map"], json!(v2));
    // 一致する map が無い (失敗にはしない)
    let out = prj.ok(&args(&[])).await;
    assert!(
        out.stderr.contains(&format!(
            "current ({release_b}) は指定した map のどれとも一致しません"
        )),
        "{}",
        out.stderr
    );
    assert_eq!(
        status_json(&out),
        report(json!({
            "maps": [row_a(false)],
            "current_release": release_b,
            "matched_map": null,
            "in_sync": false,
        }))
    );
    // 読めない map はエラー
    prj.fail(
        &args(&["--map", "maps/none.map"]),
        "map ファイルがありません",
    )
    .await;
    std::fs::write(prj.root.join("maps/bad.map"), "not a map\n").unwrap();
    prj.fail(&args(&["--map", "maps/bad.map"]), "map の形式が違います")
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_map_and_switch_need_single_route() {
    let prj = Project::standard();
    let toml_path = prj.root.join("pocket.toml");
    let mut text = std::fs::read_to_string(&toml_path).unwrap();
    text.push_str(
        r#"
[[cloudfront.web.routes]]
path_pattern = "/assets/*"
ref = "assets"
versioning = "object_hash"
sources = [
    { name = "assets", dir = "assets" },
]
"#,
    );
    std::fs::write(&toml_path, text).unwrap();
    prj.write("assets/c.txt", b"C");
    let narrow = "route を 1 つに絞って指定してください";
    let publish = |extra: &[&'static str]| -> Vec<&'static str> {
        let mut args = vec![
            "publish",
            "--stage",
            STAGE,
            "--hash-generate",
            "--no-switch",
            "--map",
            V2_MAP,
        ];
        args.extend_from_slice(extra);
        args
    };
    prj.fail(&publish(&[]), &format!("--map は {narrow}")).await;
    prj.fail(
        &["status", "--stage", STAGE, "--map", V2_MAP],
        &format!("--map は {narrow}"),
    )
    .await;
    let zeros = "0".repeat(16);
    let error = prj
        .fail(
            &["switch", "--stage", STAGE, "--release", &zeros],
            &format!("switch は {narrow}"),
        )
        .await;
    assert!(error.contains("web/static, web/assets"), "{error}");
    assert_eq!(prj.keys(), set([]));
    assert!(!prj.root.join(V2_MAP).exists());
    // 絞れば通る
    prj.ok(&publish(&["--route", "static"])).await;
    let release_id = map_at(&prj.root.join(V2_MAP)).release_id();
    prj.ok(&[
        "switch", "--stage", STAGE, "--route", "static", "--map", V2_MAP,
    ])
    .await;
    assert_eq!(prj.current_release(), release_id);
    let out = prj
        .ok(&[
            "status", "--stage", STAGE, "--route", "static", "--map", V2_MAP,
        ])
        .await;
    assert_eq!(status_json(&out)["in_sync"], json!(true));
}
