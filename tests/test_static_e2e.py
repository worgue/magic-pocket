"""Rust 版 `pocket static` の e2e。

project dir と moto server 上の bucket に対して `pocket static` をコマンドとして
実行し、S3 の key 集合と checksum・map 本文・release 表・current・終了コード・
stderr の要旨を明示の値で確かめる。Python 版との parity テスト
(Python 版 `pocket static` の削除で廃止) の各ケースを引き継いでいる。

バイナリの build と moto server は tests/conftest.py の fixture を使う。
"""

from __future__ import annotations

import hashlib
import json
import re
import shutil
import subprocess
from pathlib import Path

import pytest

from pocket.static.mapfile import StaticMap
from pocket.static.release import decode_release

REGION = "ap-northeast-1"  # conftest の moto_s3 と同じ region
STAGE = "dev"
BUCKET = "e2e-static"
META = ".pocket/static/web/static/"
IMMUTABLE = "public, max-age=31536000, immutable"


def _sha(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


A_KEY = "static/img/a.%s.jpg" % _sha(b"A")[:16]
B_KEY = "static/b.%s.txt" % _sha(b"B")[:16]
CHUNK_KEY = "static/app/_app/chunk-abc.js"


def _git(cwd: Path, *args: str) -> str:
    result = subprocess.run(  # noqa: S603 shell=False + 制御された引数
        ["git", *args],  # noqa: S607 git は PATH 前提の標準ツール
        cwd=cwd,
        capture_output=True,
        text=True,
        check=True,
    )
    return result.stdout


def _toml(sources: str) -> str:
    return (
        '[general]\nregion = "%s"\nproject_name = "e2e"\nstages = ["dev"]\n\n'
        '[s3]\nbucket_name_format = "%s"\n\n'
        '[cloudfront.web]\ndomain = "cdn.example.com"\n\n'
        "[[cloudfront.web.routes]]\n"
        'is_default = true\nis_spa = true\norigin_path = "/spa"\n\n'
        "[[cloudfront.web.routes]]\n"
        'path_pattern = "/static/*"\nref = "static"\nversioning = "object_hash"\n'
        "sources = [\n%s\n]\n" % (REGION, BUCKET, sources)
    )


DEFAULT_SOURCES = (
    '    { name = "data", dir = "data", exclude = ["*.tmp"] },\n'
    '    { name = "code", dir = "build", hashed = false, prefix = "app/" },'
)


class Project:
    """object_hash route を 1 つ持つ project dir と、その bucket。"""

    def __init__(self, root: Path, pocket_rs, s3, sources=DEFAULT_SOURCES):
        self.root = root
        self.pocket_rs = pocket_rs
        self.s3 = s3
        root.mkdir()
        (root / "pocket.toml").write_text(_toml(sources), encoding="utf-8")
        _git(root, "init", "-q")
        _git(root, "config", "user.email", "test@example.com")
        _git(root, "config", "user.name", "test")

    def write(self, rel: str, data: bytes):
        path = self.root / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)

    def run(
        self,
        *args: str,
        stdin: str = "",
        env: dict | None = None,
        cwd: Path | None = None,
    ):
        return self.pocket_rs.run(
            cwd or self.root, "static", *args, stdin=stdin, env=env
        )

    def ok(self, *args: str, env: dict | None = None, cwd: Path | None = None):
        res = self.run(*args, env=env, cwd=cwd)
        assert res.returncode == 0, res.stderr + res.stdout
        return res

    def fail(
        self,
        *args: str,
        match: str,
        stdin: str = "",
        env: dict | None = None,
        cwd: Path | None = None,
    ):
        res = self.run(*args, stdin=stdin, env=env, cwd=cwd)
        assert res.returncode != 0, res.stdout
        assert match in res.stderr, res.stderr
        return res

    def commit_map(self):
        _git(self.root, "add", "pocket_static")
        _git(self.root, "commit", "-q", "-m", "map")

    @property
    def map_file(self) -> Path:
        return self.root / "pocket_static/web-static.map"

    def static_map(self) -> StaticMap:
        return StaticMap.loads(self.map_file.read_text(encoding="utf-8"))

    # --- S3 の観測 ---

    def keys(self) -> set[str]:
        res = self.s3.list_objects_v2(Bucket=BUCKET)
        return {o["Key"] for o in res.get("Contents", [])}

    def content_keys(self) -> set[str]:
        return {k for k in self.keys() if not k.startswith(META)}

    def body(self, key: str) -> bytes:
        return self.s3.get_object(Bucket=BUCKET, Key=key)["Body"].read()

    def head(self, key: str) -> dict:
        return self.s3.head_object(Bucket=BUCKET, Key=key, ChecksumMode="ENABLED")

    def current(self) -> dict | None:
        try:
            res = self.s3.get_object(Bucket=BUCKET, Key=META + "current")
        except self.s3.exceptions.NoSuchKey:
            return None
        return json.loads(res["Body"].read())

    def current_raw(self) -> tuple[bytes, str]:
        """current の本文と ETag (書き換わっていないことの確認用)。"""
        res = self.s3.get_object(Bucket=BUCKET, Key=META + "current")
        return res["Body"].read(), res["ETag"]

    def releases(self) -> dict[str, dict]:
        """release id → release 表 (decode 済み)。"""
        prefix, suffix = META + "releases/", ".json.gz"
        return {
            key[len(prefix) : -len(suffix)]: decode_release(self.body(key))
            for key in self.keys()
            if key.startswith(prefix)
        }

    def assert_object(self, key: str, body: bytes, cache_control: str | None):
        """key の本文・ETag・Cache-Control を確かめる。

        moto server は ChecksumSHA256 を保存しない (HEAD で返さない) ため、内容は
        本文と ETag (単一 part の MD5) で見る。pocket の照合もこの場合は
        ETag に落ちる。
        """
        assert self.body(key) == body
        head = self.head(key)
        md5 = hashlib.md5(body, usedforsecurity=False).hexdigest()
        assert head["ETag"] == '"%s"' % md5
        assert head.get("CacheControl") == cache_control


@pytest.fixture
def s3_bucket(moto_s3):
    moto_s3.create_bucket(
        Bucket=BUCKET, CreateBucketConfiguration={"LocationConstraint": REGION}
    )
    yield moto_s3
    objects = moto_s3.list_objects_v2(Bucket=BUCKET).get("Contents", [])
    if objects:
        moto_s3.delete_objects(
            Bucket=BUCKET,
            Delete={"Objects": [{"Key": o["Key"]} for o in objects], "Quiet": True},
        )
    moto_s3.delete_bucket(Bucket=BUCKET)


@pytest.fixture
def make_project(tmp_path, pocket_rs, s3_bucket):
    def _make(sources: str = DEFAULT_SOURCES, name: str = "prj") -> Project:
        return Project(tmp_path / name, pocket_rs, s3_bucket, sources)

    return _make


@pytest.fixture
def prj(make_project) -> Project:
    project = make_project()
    project.write("data/img/a.jpg", b"A")
    project.write("data/b.txt", b"B")
    project.write("data/skip.tmp", b"T")
    project.write("build/_app/chunk-abc.js", b"V")
    return project


_SUMMARY = re.compile(
    r"release (?P<release>[0-9a-f]{16}) を公開しました \(upload (?P<upload>\d+), "
    r"copy (?P<copy>\d+), skip (?P<skip>\d+), 照合 (?P<verified>\d+)\)"
)


def _counts(stderr: str) -> dict[str, int]:
    """publish の要約行の件数 (upload / copy / skip / verified)。"""
    m = _SUMMARY.search(stderr)
    assert m, stderr
    return {k: int(v) for k, v in m.groupdict().items() if k != "release"}


def _release_in_summary(stderr: str) -> str:
    m = _SUMMARY.search(stderr)
    assert m, stderr
    return m.group("release")


def test_hash_generate_writes_map(prj: Project):
    prj.ok("hash", "generate", "--stage", STAGE)
    static_map = prj.static_map()
    assert static_map.route == "web/static"
    assert set(static_map.entries) == {"img/a.jpg", "b.txt", "app/_app/chunk-abc.js"}
    a = static_map.entries["img/a.jpg"]
    assert a.sha256 == _sha(b"A")
    assert a.source == "data"
    assert a.hashed is True
    chunk = static_map.entries["app/_app/chunk-abc.js"]
    assert chunk.sha256 == _sha(b"V")
    assert chunk.source == "code"
    assert chunk.hashed is False
    assert prj.keys() == set()  # hash generate は S3 に触らない


def test_first_publish(prj: Project):
    res = prj.ok("publish", "--stage", STAGE, "--hash-generate")
    assert _counts(res.stderr) == {"upload": 3, "copy": 0, "skip": 0, "verified": 0}
    release_id = prj.static_map().release_id
    assert _release_in_summary(res.stderr) == release_id
    assert prj.content_keys() == {A_KEY, B_KEY, CHUNK_KEY}
    prj.assert_object(A_KEY, b"A", IMMUTABLE)
    prj.assert_object(B_KEY, b"B", IMMUTABLE)
    prj.assert_object(CHUNK_KEY, b"V", IMMUTABLE)
    # current は map 本文の sha256 と release を指す
    current = prj.current()
    assert current is not None
    assert current["release"] == release_id
    assert current["map_sha256"] == _sha(prj.map_file.read_bytes())
    assert set(current) == {"version", "release", "map_sha256", "published_at"}
    # release 表は論理 path → key prefix 配下の key (runtime の resolver が読む)
    assert prj.releases() == {
        release_id: {
            "version": 1,
            "release": release_id,
            "route": "web/static",
            "entries": {
                "app/_app/chunk-abc.js": CHUNK_KEY.removeprefix("static/"),
                "b.txt": B_KEY.removeprefix("static/"),
                "img/a.jpg": A_KEY.removeprefix("static/"),
            },
        }
    }


def test_republish_without_change_uploads_nothing(prj: Project):
    prj.ok("publish", "--stage", STAGE, "--hash-generate")
    keys_before = prj.keys()
    res = prj.ok("publish", "--stage", STAGE, "--allow-dirty")
    # hashed は skip、plain (chunk-abc.js) は内容を照合する
    assert _counts(res.stderr) == {"upload": 0, "copy": 0, "skip": 2, "verified": 1}
    assert prj.keys() == keys_before


def test_replace_one_file_uploads_only_that_key(prj: Project):
    prj.ok("publish", "--stage", STAGE, "--hash-generate")
    first_release = prj.static_map().release_id
    prj.write("data/img/a.jpg", b"A2")
    res = prj.ok("publish", "--stage", STAGE, "--hash-generate")
    assert _counts(res.stderr) == {"upload": 1, "copy": 0, "skip": 1, "verified": 1}
    new_key = "static/img/a.%s.jpg" % _sha(b"A2")[:16]
    assert prj.content_keys() == {A_KEY, new_key, B_KEY, CHUNK_KEY}
    prj.assert_object(A_KEY, b"A", IMMUTABLE)  # 旧版は残す
    prj.assert_object(new_key, b"A2", IMMUTABLE)
    second_release = prj.static_map().release_id
    assert second_release != first_release
    assert prj.current()["release"] == second_release  # type: ignore[index]
    assert set(prj.releases()) == {first_release, second_release}


def test_verify_mode_rejects_local_change(prj: Project):
    prj.ok("publish", "--stage", STAGE, "--hash-generate")
    prj.commit_map()
    before = prj.current()
    keys_before = prj.keys()
    prj.write("data/img/a.jpg", b"A2")
    prj.fail("publish", "--stage", STAGE, match="map と違う: img/a.jpg")
    # 照合で止まったら current も S3 も動かない
    assert prj.current() == before
    assert prj.keys() == keys_before


def test_verify_mode_rejects_untracked_or_dirty_map(prj: Project):
    prj.ok("publish", "--stage", STAGE, "--hash-generate")
    prj.fail("publish", "--stage", STAGE, match="untracked")
    prj.commit_map()
    prj.ok("publish", "--stage", STAGE)  # commit 済みなら通る
    prj.map_file.write_text(
        prj.map_file.read_text() + "extra.txt\t%s\tdata\tH\n" % ("c" * 64)
    )
    prj.fail("publish", "--stage", STAGE, match="commit 済みの内容と違います")


def test_verify_mode_outside_git_continues(prj: Project):
    shutil.rmtree(prj.root / ".git")
    prj.ok("publish", "--stage", STAGE, "--hash-generate")
    res = prj.ok("publish", "--stage", STAGE)
    assert _counts(res.stderr) == {"upload": 0, "copy": 0, "skip": 2, "verified": 1}
    assert prj.content_keys() == {A_KEY, B_KEY, CHUNK_KEY}


def test_missing_local_file_is_ok_when_key_exists(prj: Project):
    prj.ok("publish", "--stage", STAGE, "--hash-generate")
    (prj.root / "data/img/a.jpg").unlink()
    res = prj.ok("publish", "--stage", STAGE, "--allow-dirty")
    assert _counts(res.stderr)["upload"] == 0
    prj.assert_object(A_KEY, b"A", IMMUTABLE)


def test_missing_local_and_s3_is_error(prj: Project):
    prj.ok("publish", "--stage", STAGE, "--hash-generate")
    before = prj.current()
    (prj.root / "data/img/a.jpg").unlink()
    prj.s3.delete_object(Bucket=BUCKET, Key=A_KEY)
    prj.fail(
        "publish",
        "--stage",
        STAGE,
        "--allow-dirty",
        match="ローカルにも S3 にも無い: img/a.jpg",
    )
    assert prj.current() == before


def test_plain_entry_content_change_is_rejected(prj: Project):
    prj.ok("publish", "--stage", STAGE, "--hash-generate")
    before = prj.current()
    prj.write("build/_app/chunk-abc.js", b"V2")
    prj.fail(
        "publish", "--stage", STAGE, "--hash-generate", match="名前も変えてください"
    )
    assert prj.current() == before
    prj.assert_object(CHUNK_KEY, b"V", IMMUTABLE)


def test_resume_after_partial_upload(prj: Project):
    """前回が途中で止まった状態 (一部の key だけある、current 無し) から続きを上げる"""
    prj.s3.put_object(Bucket=BUCKET, Key=B_KEY, Body=b"B")
    prj.s3.put_object(Bucket=BUCKET, Key=CHUNK_KEY, Body=b"V")
    res = prj.ok("publish", "--stage", STAGE, "--hash-generate")
    # 上げ終わった b.txt は skip、plain の chunk は照合、残りの img/a.jpg だけ upload
    assert _counts(res.stderr) == {"upload": 1, "copy": 0, "skip": 1, "verified": 1}
    assert prj.content_keys() == {A_KEY, B_KEY, CHUNK_KEY}
    prj.assert_object(A_KEY, b"A", IMMUTABLE)
    assert prj.current()["release"] == prj.static_map().release_id  # type: ignore[index]


def test_existing_plain_key_same_content_is_verified_different_is_error(
    prj: Project,
):
    """同じ key に同じ内容が先にあれば照合して通り、違う内容ならエラー

    plain entry は既定でも照合する。
    """
    prj.s3.put_object(Bucket=BUCKET, Key=CHUNK_KEY, Body=b"V")
    res = prj.ok("publish", "--stage", STAGE, "--hash-generate")
    assert _counts(res.stderr)["verified"] == 1
    before = prj.current()
    prj.write("build/_app/chunk-abc.js", b"V3")
    prj.s3.put_object(Bucket=BUCKET, Key=CHUNK_KEY, Body=b"other")
    prj.fail("publish", "--stage", STAGE, "--hash-generate", match="内容")
    assert prj.current() == before
    assert prj.body(CHUNK_KEY) == b"other"  # 既存 key は上書きしない


def test_verify_existing_flag_checks_hashed_keys_too(prj: Project):
    prj.s3.put_object(Bucket=BUCKET, Key=A_KEY, Body=b"other")
    res = prj.ok(
        "publish", "--stage", STAGE, "--hash-generate"
    )  # 既定は hashed を skip
    assert _counts(res.stderr) == {"upload": 2, "copy": 0, "skip": 1, "verified": 0}
    prj.fail(
        "publish",
        "--stage",
        STAGE,
        "--hash-generate",
        "--verify-existing",
        match="内容",
    )
    assert prj.body(A_KEY) == b"other"


def test_rel_key_collision_is_rejected(make_project):
    sources = (
        '    { name = "h", dir = "h" },\n    { name = "p", dir = "p", hashed = false },'
    )
    prj = make_project(sources)
    prj.write("h/a.js", b"A")
    prj.write("p/a.%s.js" % _sha(b"A")[:16], b"other")
    prj.fail("publish", "--stage", STAGE, "--hash-generate", match="両方から導かれます")
    assert prj.keys() == set()


def test_logical_path_collision_between_sources_is_rejected(make_project):
    sources = '    { name = "x", dir = "x" },\n    { name = "y", dir = "y" },'
    prj = make_project(sources)
    prj.write("x/a.txt", b"A")
    prj.write("y/a.txt", b"B")
    prj.fail("publish", "--stage", STAGE, "--hash-generate", match="両方にあります")
    assert prj.keys() == set()


def test_include_exclude_patterns(make_project):
    """include / exclude は gitignore 風 pattern として解釈する"""
    sources = (
        '    { name = "d", dir = "d",'
        ' exclude = ["*.tmp", "!keep.tmp", "/root.txt", "deep/", "build"] },\n'
        '    { name = "i", dir = "i", prefix = "i/",'
        ' include = ["sub/**", "*.md"], exclude = ["*.tmp", "sub/x/"] },'
    )
    prj = make_project(sources)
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
    ]:
        prj.write(rel, rel.encode())
    prj.ok("hash", "generate", "--stage", STAGE)
    assert sorted(prj.static_map().entries) == [
        "a.txt",
        "i/other/b.md",
        "i/sub/a.txt",
        "i/top.md",
        "sub/keep.tmp",
        "sub/root.txt",
        "写真 1.jpg",
    ]


def test_adopt_copies_matching_flat_key(prj: Project):
    prj.s3.put_object(Bucket=BUCKET, Key="static/img/a.jpg", Body=b"A")
    prj.s3.put_object(Bucket=BUCKET, Key="static/b.txt", Body=b"stale")
    res = prj.ok("adopt", "--stage", STAGE, "--hash-generate")
    # 内容が一致する平置き key は copy、違う / 無いものは upload
    assert _counts(res.stderr) == {"upload": 2, "copy": 1, "skip": 0, "verified": 0}
    assert prj.content_keys() == {
        "static/img/a.jpg",  # 平置きは消さない
        "static/b.txt",
        A_KEY,
        B_KEY,
        CHUNK_KEY,
    }
    prj.assert_object(A_KEY, b"A", IMMUTABLE)
    prj.assert_object(B_KEY, b"B", IMMUTABLE)
    assert prj.body("static/b.txt") == b"stale"
    assert prj.current()["release"] == prj.static_map().release_id  # type: ignore[index]


def test_purge_deletes_only_release_referenced_keys(prj: Project):
    prj.ok("publish", "--stage", STAGE, "--hash-generate")
    prj.write("data/img/a.jpg", b"A2")
    prj.ok("publish", "--stage", STAGE, "--hash-generate")
    new_a_key = "static/img/a.%s.jpg" % _sha(b"A2")[:16]
    prj.s3.put_object(Bucket=BUCKET, Key="static/unrelated.txt", Body=b"keep")
    keys_before = prj.keys()
    meta_before = {k: prj.body(k) for k in keys_before if k.startswith(META)}
    assert len(meta_before) == 3  # current + release 表 2 つ
    # 2 release が参照する key 4 件 (a の新旧・b・chunk) が対象
    res = prj.ok("purge", "--stage", STAGE, "--dry-run")
    assert "削除対象 4 件" in res.stderr
    assert prj.keys() == keys_before
    # 確認プロンプトに答えなければ消さない
    prj.fail("purge", "--stage", STAGE, match="Abort")
    assert prj.keys() == keys_before
    res = prj.ok("purge", "--stage", STAGE, "-y")
    assert "4 件を削除しました" in res.stderr
    assert prj.content_keys() == {"static/unrelated.txt"}
    # current と release 表は本文ごと残す
    meta_after = {k: prj.body(k) for k in prj.keys() if k.startswith(META)}
    assert meta_after == meta_before
    # purge → publish で同じ key に戻る
    res = prj.ok("publish", "--stage", STAGE, "--allow-dirty")
    assert _counts(res.stderr)["upload"] == 3
    assert prj.content_keys() == {"static/unrelated.txt", new_a_key, B_KEY, CHUNK_KEY}
    prj.assert_object(new_a_key, b"A2", IMMUTABLE)


def _status(res: subprocess.CompletedProcess[str], root: Path) -> dict:
    stdout = res.stdout
    report = json.loads(stdout[: stdout.index("\n}") + 2])
    report.pop("published_at", None)
    report["map"] = report["map"].replace(str(root), "<root>")
    return report


def test_status_report(prj: Project):
    base = {
        "route": "web/static",
        "bucket": BUCKET,
        "key_prefix": "static/",
        "map": "<root>/pocket_static/web-static.map",
    }
    res = prj.ok("status", "--stage", STAGE)
    assert "まだ publish されていません" in res.stderr
    assert _status(res, prj.root) == {**base, "in_sync": False}
    prj.ok("publish", "--stage", STAGE, "--hash-generate")
    release_id = prj.static_map().release_id
    res = prj.ok("status", "--stage", STAGE)
    assert "current は map と一致しています" in res.stderr
    assert _status(res, prj.root) == {
        **base,
        "map_release": release_id,
        "map_entries": 3,
        "current_release": release_id,
        "in_sync": True,
    }
    prj.write("data/img/a.jpg", b"A2")
    prj.ok("hash", "generate", "--stage", STAGE)
    new_release = prj.static_map().release_id
    res = prj.ok("status", "--stage", STAGE)
    assert _status(res, prj.root) == {
        **base,
        "map_release": new_release,
        "map_entries": 3,
        "current_release": release_id,
        "in_sync": False,
    }


def test_map_from_other_route_is_rejected(prj: Project):
    prj.ok("publish", "--stage", STAGE, "--hash-generate")
    prj.map_file.write_text(
        prj.map_file.read_text().replace("# route: web/static", "# route: web/other")
    )
    prj.fail(
        "publish", "--stage", STAGE, "--allow-dirty", match="route web/other の map"
    )


def test_target_selection_and_stage_env(prj: Project):
    env = {"POCKET_DEPLOY_STAGE": STAGE}
    prj.ok("status", "--name", "web", "--route", "static", env=env)
    prj.ok("status", "--route", "/static/*", env=env)
    prj.fail(
        "status", "--name", "nope", match="cloudfront 'nope' is not configured", env=env
    )
    prj.fail(
        "status", "--route", "nope", match="route がありません (route nope)", env=env
    )


# --- release を先に上げて、後から切り替える (--map / --no-switch / switch) ---

A2_KEY = "static/img/a.%s.jpg" % _sha(b"A2")[:16]
V2_MAP = "maps/v2.map"
_UPLOADED = re.compile(
    r"release (?P<release>[0-9a-f]{16}) を上げました \(upload (\d+),"
)


def _map_release(path: Path) -> str:
    return StaticMap.loads(path.read_text(encoding="utf-8")).release_id


@pytest.fixture
def two_releases(prj: Project) -> tuple[Project, str, str]:
    """release A (current) と、--no-switch で上げた release B (v2.map) がある状態。"""
    prj.ok("publish", "--stage", STAGE, "--hash-generate")
    release_a = prj.static_map().release_id
    prj.write("data/img/a.jpg", b"A2")
    prj.ok(
        "publish", "--stage", STAGE, "--map", V2_MAP, "--hash-generate", "--no-switch"
    )
    release_b = _map_release(prj.root / V2_MAP)
    assert release_a != release_b
    return prj, release_a, release_b


def test_no_switch_first_publish_leaves_current_absent(prj: Project):
    res = prj.ok("publish", "--stage", STAGE, "--hash-generate", "--no-switch")
    release_id = prj.static_map().release_id
    m = _UPLOADED.search(res.stderr)
    assert m and m.group("release") == release_id, res.stderr
    assert "current は切り替えていません" in res.stderr
    assert prj.current() is None
    assert set(prj.releases()) == {release_id}
    assert prj.content_keys() == {A_KEY, B_KEY, CHUNK_KEY}


def test_no_switch_with_map_keeps_current_and_configured_map(prj: Project):
    prj.ok("publish", "--stage", STAGE, "--hash-generate")
    release_a = prj.static_map().release_id
    current_before = prj.current_raw()
    map_before = prj.map_file.read_bytes()
    prj.write("data/img/a.jpg", b"A2")
    prj.ok(
        "publish", "--stage", STAGE, "--map", V2_MAP, "--hash-generate", "--no-switch"
    )
    release_b = _map_release(prj.root / V2_MAP)
    assert prj.current_raw() == current_before  # 本文も ETag も A のまま
    assert prj.current()["release"] == release_a  # type: ignore[index]
    assert set(prj.releases()) == {release_a, release_b}
    assert prj.releases()[release_b]["entries"]["img/a.jpg"] == A2_KEY.removeprefix(
        "static/"
    )
    prj.assert_object(A2_KEY, b"A2", IMMUTABLE)
    assert prj.content_keys() == {A_KEY, A2_KEY, B_KEY, CHUNK_KEY}
    assert prj.map_file.read_bytes() == map_before  # 設定の map は書き換えない


def test_map_option_verify_mode_checks_git_state(two_releases):
    prj, _, release_b = two_releases
    current_before = prj.current_raw()
    v2 = prj.root / V2_MAP
    args = ("publish", "--stage", STAGE, "--no-switch", "--map")
    # 未 commit の map は拒否、--allow-dirty で通る
    prj.fail(*args, V2_MAP, match="untracked")
    prj.ok(*args, V2_MAP, "--allow-dirty")
    _git(prj.root, "add", "maps")
    _git(prj.root, "commit", "-q", "-m", "v2")
    # 下位 dir から相対 path で指定しても、同じ map の commit 状態を見る
    sub = prj.root / "data"
    res = prj.ok(*args, "../" + V2_MAP, cwd=sub)
    m = _UPLOADED.search(res.stderr)
    assert m and m.group("release") == release_b, res.stderr
    committed = v2.read_text()
    v2.write_text(committed + "extra.txt\t%s\tdata\tH\n" % ("c" * 64))
    prj.fail(*args, "../" + V2_MAP, match="commit 済みの内容と違います", cwd=sub)
    v2.write_text(committed)
    (prj.root / "maps/v3.map").write_text(committed)
    prj.fail(*args, "../maps/v3.map", match="untracked", cwd=sub)
    # 別 route の map は拒否
    v2.write_text(committed.replace("# route: web/static", "# route: web/other"))
    prj.fail(*args, V2_MAP, "--allow-dirty", match="route web/other の map")
    assert prj.current_raw() == current_before


def test_map_option_outside_git_continues(prj: Project, tmp_path: Path):
    """git の外にある map は、commit 状態を確かめられない旨を出して続ける"""
    outside = tmp_path / "outside" / "v1.map"
    prj.ok("publish", "--stage", STAGE, "--map", str(outside), "--hash-generate")
    res = prj.ok("publish", "--stage", STAGE, "--map", str(outside))
    assert "map の commit 状態を確認できません" in res.stderr
    assert prj.current()["release"] == _map_release(outside)  # type: ignore[index]
    assert not prj.map_file.exists()


def test_switch_by_map_and_by_release(two_releases):
    prj, release_a, release_b = two_releases
    keys_before = prj.keys()
    res = prj.ok("switch", "--stage", STAGE, "--map", V2_MAP)
    assert "current を %s → %s に切り替えました" % (release_a, release_b) in res.stderr
    current = prj.current()
    assert current is not None
    assert current["release"] == release_b
    assert current["map_sha256"] == _sha((prj.root / V2_MAP).read_bytes())
    assert set(current) == {"version", "release", "map_sha256", "published_at"}
    # release id で戻す (map が手元に無くてもよい)。map_sha256 は書かない
    res = prj.ok("switch", "--stage", STAGE, "--release", release_a)
    assert "current を %s → %s に切り替えました" % (release_b, release_a) in res.stderr
    current = prj.current()
    assert current is not None
    assert current["release"] == release_a
    assert set(current) == {"version", "release", "published_at"}
    # 同じ release への switch は current を書かない
    before = prj.current_raw()
    res = prj.ok("switch", "--stage", STAGE, "--release", release_a)
    assert "既に current です" in res.stderr
    assert prj.current_raw() == before
    assert prj.keys() == keys_before  # switch は current 以外を書かない


def test_switch_without_current_creates_it(prj: Project):
    prj.ok("publish", "--stage", STAGE, "--hash-generate", "--no-switch")
    release_id = prj.static_map().release_id
    res = prj.ok("switch", "--stage", STAGE, "--release", release_id)
    assert "current を 無し → %s に切り替えました" % release_id in res.stderr
    assert prj.current()["release"] == release_id  # type: ignore[index]


def test_switch_rejects_unknown_release_and_bad_arguments(two_releases):
    prj, _, release_b = two_releases
    before = prj.current_raw()
    prj.fail(
        "switch",
        "--stage",
        STAGE,
        "--release",
        "0" * 16,
        match="release %s の release 表が S3 にありません" % ("0" * 16),
    )
    # 上げていない map (release 表が無い) も同じ
    prj.write("data/img/a.jpg", b"A3")
    prj.ok("hash", "generate", "--stage", STAGE)
    prj.fail(
        "switch",
        "--stage",
        STAGE,
        "--map",
        "pocket_static/web-static.map",
        match="release 表が S3 にありません",
    )
    for bad in ["xyz", release_b.upper() + "G", release_b[:15], "../current"]:
        prj.fail(
            "switch", "--stage", STAGE, "--release", bad, match="release id の形が"
        )
    prj.fail(
        "switch",
        "--stage",
        STAGE,
        "--map",
        V2_MAP,
        "--release",
        release_b,
        match="cannot be used with",
    )
    prj.fail("switch", "--stage", STAGE, match="--map <FILE>")
    prj.fail(
        "switch",
        "--stage",
        STAGE,
        "--map",
        "maps/none.map",
        match="map ファイルがありません",
    )
    assert prj.current_raw() == before


def test_switch_after_purge_is_rejected(two_releases):
    """purge 後は release 表だけが残る。object の無い release へは切り替えない"""
    prj, release_a, release_b = two_releases
    prj.ok("purge", "--stage", STAGE, "-y")
    before = prj.current_raw()
    # 今の current と同じ release でも、確認を飛ばして成功にしない
    res = prj.fail(
        "switch",
        "--stage",
        STAGE,
        "--release",
        release_a,
        match="参照する object が S3 にありません (3 件",
    )
    assert A_KEY in res.stderr
    prj.fail(
        "switch",
        "--stage",
        STAGE,
        "--release",
        release_b,
        match="参照する object が S3 にありません (3 件",
    )
    assert prj.current_raw() == before


RIVAL_CURRENT = b'{"version": 1, "release": "ffffffffffffffff"}'
CONFLICT = "別の publish / switch が同じ route の current を更新しました"


@pytest.fixture
def rival_writes_current(monkeypatch):
    """current への条件付き PUT が届いた時点で、先に別の本文を current に書く。

    並行する publish / switch が、こちらが current を読んだ後・書く前に切り替えた状態を
    作る (moto server は同じ process の thread で動くので、応答 class を包める)。
    戻り値の list に、割り込んだ回数ぶんの条件 header を積む。
    """
    from moto.s3.responses import S3Response

    original = S3Response.put_object
    seen: list[str] = []

    def put_object(self):
        conditional = [h for h in ("If-Match", "If-None-Match") if self.headers.get(h)]
        if self.parse_key_name() == META + "current" and conditional and not seen:
            seen.extend(conditional)
            self.backend.put_object(self.bucket_name, META + "current", RIVAL_CURRENT)
        return original(self)

    monkeypatch.setattr(S3Response, "put_object", put_object)
    return seen


def test_switch_conflict_when_current_changes_concurrently(
    two_releases, rival_writes_current
):
    prj, _, release_b = two_releases
    prj.fail("switch", "--stage", STAGE, "--release", release_b, match=CONFLICT)
    assert rival_writes_current == ["If-Match"]
    assert prj.current_raw()[0] == RIVAL_CURRENT  # 先に書いた側の current のまま


@pytest.fixture
def rival_writes_current_during_checks(monkeypatch):
    """次の ListObjectsV2 (switch の object の確認) の前に current を書き換える。

    current を読んだ後・確認が終わる前に、並行する処理が切り替えた状態を作る。
    """
    from moto.s3.responses import S3Response

    original = S3Response.list_objects_v2
    seen: list[str] = []

    def list_objects_v2(self):
        if not seen:
            seen.append(self.bucket_name)
            self.backend.put_object(self.bucket_name, META + "current", RIVAL_CURRENT)
        return original(self)

    monkeypatch.setattr(S3Response, "list_objects_v2", list_objects_v2)
    return seen


def test_switch_to_same_release_conflicts_when_current_changes_concurrently(
    two_releases, rival_writes_current_during_checks
):
    """書き込みを省く経路 (切り替え先 = 今の current) でも、並行する変更を見逃さない"""
    prj, release_a, _ = two_releases
    res = prj.fail("switch", "--stage", STAGE, "--release", release_a, match=CONFLICT)
    assert "既に current です" not in res.stderr
    assert rival_writes_current_during_checks == [BUCKET]
    assert prj.current_raw()[0] == RIVAL_CURRENT


def test_switch_conflict_when_current_is_created_concurrently(
    prj: Project, rival_writes_current
):
    prj.ok("publish", "--stage", STAGE, "--hash-generate", "--no-switch")
    assert rival_writes_current == []  # 切り替えない publish は current に PUT しない
    prj.fail(
        "switch",
        "--stage",
        STAGE,
        "--release",
        prj.static_map().release_id,
        match=CONFLICT,
    )
    assert rival_writes_current == ["If-None-Match"]
    assert prj.current_raw()[0] == RIVAL_CURRENT


def test_publish_conflict_when_current_changes_concurrently(
    prj: Project, rival_writes_current
):
    prj.s3.put_object(Bucket=BUCKET, Key=META + "current", Body=b"{}")
    prj.fail("publish", "--stage", STAGE, "--hash-generate", match=CONFLICT)
    assert rival_writes_current == ["If-Match"]
    assert prj.current_raw()[0] == RIVAL_CURRENT


def _status_maps(res: subprocess.CompletedProcess[str], root: Path) -> dict:
    report = json.loads(res.stdout.replace(str(root), "<root>"))
    report.pop("published_at", None)
    return report


def test_status_with_maps(prj: Project):
    v1, v2 = "<root>/pocket_static/web-static.map", "<root>/" + V2_MAP
    args = ("status", "--stage", STAGE, "--map", "pocket_static/web-static.map")
    base = {"route": "web/static", "bucket": BUCKET, "key_prefix": "static/"}
    prj.ok("hash", "generate", "--stage", STAGE)
    release_a = prj.static_map().release_id
    row_a = {"map": v1, "release": release_a, "entries": 3}
    # current が無い
    res = prj.ok(*args)
    assert "まだ publish されていません" in res.stderr
    assert _status_maps(res, prj.root) == {
        **base,
        "maps": [{**row_a, "current": False}],
        "matched_map": None,
        "in_sync": False,
    }
    prj.ok("publish", "--stage", STAGE, "--allow-dirty")
    prj.write("data/img/a.jpg", b"A2")
    prj.ok(
        "publish", "--stage", STAGE, "--map", V2_MAP, "--hash-generate", "--no-switch"
    )
    release_b = _map_release(prj.root / V2_MAP)
    row_b = {"map": v2, "release": release_b, "entries": 3}
    # 一致する map がある (current = A)
    res = prj.ok(*args, "--map", V2_MAP)
    assert "current は %s と一致しています" % (
        prj.root / "pocket_static/web-static.map"
    ) in (res.stderr)
    assert _status_maps(res, prj.root) == {
        **base,
        "maps": [{**row_a, "current": True}, {**row_b, "current": False}],
        "current_release": release_a,
        "matched_map": v1,
        "in_sync": True,
    }
    prj.ok("switch", "--stage", STAGE, "--map", V2_MAP)
    res = prj.ok(*args, "--map", V2_MAP)
    assert _status_maps(res, prj.root)["matched_map"] == v2
    # 一致する map が無い (exit 0 のまま)
    res = prj.ok(*args)
    assert (
        "current (%s) は指定した map のどれとも一致しません" % release_b in res.stderr
    )
    assert _status_maps(res, prj.root) == {
        **base,
        "maps": [{**row_a, "current": False}],
        "current_release": release_b,
        "matched_map": None,
        "in_sync": False,
    }
    # 読めない map はエラー
    prj.fail(*args, "--map", "maps/none.map", match="map ファイルがありません")
    (prj.root / "maps/bad.map").write_text("not a map\n")
    prj.fail(*args, "--map", "maps/bad.map", match="map の形式が違います")


def test_map_and_switch_need_single_route(prj: Project):
    toml = prj.root / "pocket.toml"
    toml.write_text(
        toml.read_text(encoding="utf-8") + "\n[[cloudfront.web.routes]]\n"
        'path_pattern = "/assets/*"\nref = "assets"\nversioning = "object_hash"\n'
        'sources = [\n    { name = "assets", dir = "assets" },\n]\n',
        encoding="utf-8",
    )
    prj.write("assets/c.txt", b"C")
    narrow = "route を 1 つに絞って指定してください"
    publish = ("publish", "--stage", STAGE, "--hash-generate", "--no-switch", "--map")
    prj.fail(*publish, V2_MAP, match="--map は " + narrow)
    prj.fail("status", "--stage", STAGE, "--map", V2_MAP, match="--map は " + narrow)
    res = prj.fail(
        "switch", "--stage", STAGE, "--release", "0" * 16, match="switch は " + narrow
    )
    assert "web/static, web/assets" in res.stderr
    assert prj.keys() == set()
    assert not (prj.root / V2_MAP).exists()
    # 絞れば通る
    prj.ok(*publish, V2_MAP, "--route", "static")
    release_id = _map_release(prj.root / V2_MAP)
    prj.ok("switch", "--stage", STAGE, "--route", "static", "--map", V2_MAP)
    assert prj.current()["release"] == release_id  # type: ignore[index]
    res = prj.ok("status", "--stage", STAGE, "--route", "static", "--map", V2_MAP)
    assert json.loads(res.stdout)["in_sync"] is True
