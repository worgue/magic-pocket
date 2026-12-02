"""`pocket` のバイナリを実行して確かめるもの (AWS は呼ばない)。

CLI の挙動のテストは Rust 側 (`crates/pocket-cli/src` の `#[cfg(test)]`) にあり、
AWS の応答はそこで差し替える。ここに置くのは、プロセスの入口でしか確かめられないこと:
引数の誤りの終了コード、エラーの終了コードと `Error: ` の形、環境変数から読む stage、
実行した dir から上へ辿る pocket.toml の探索。
pocket のバイナリは tests/conftest.py の fixture が cargo build する。
"""

from __future__ import annotations

import subprocess
from importlib.metadata import version
from pathlib import Path

import pytest
from conftest import PocketRs

STAGE = "dev"

TOML = """\
[general]
region = "ap-northeast-1"
project_name = "bin"
stages = ["dev"]

[s3]
bucket_name_format = "bin-static"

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
    { name = "data", dir = "data" },
]
"""


class Bin:
    def __init__(self, pocket_rs: PocketRs, root: Path):
        self.pocket_rs = pocket_rs
        self.root = root

    def run(
        self, *args: str, cwd: Path | None = None, env: dict | None = None
    ) -> subprocess.CompletedProcess[str]:
        return self.pocket_rs.run(cwd or self.root, *args, env=env)


@pytest.fixture
def prj(tmp_path: Path, pocket_rs: PocketRs) -> Bin:
    root = tmp_path / "prj"
    (root / "data" / "img").mkdir(parents=True)
    (root / "pocket.toml").write_text(TOML)
    (root / "data" / "img" / "a.jpg").write_bytes(b"A")
    return Bin(pocket_rs, root)


def _map(prj: Bin) -> Path:
    return prj.root / "pocket_static" / "web-static.map"


def test_stage_from_option(prj: Bin):
    res = prj.run("static", "hash", "generate", "--stage", STAGE)
    assert res.returncode == 0, res.stderr
    assert res.stdout == ""
    assert f"{_map(prj)} を書きました (1 件, release " in res.stderr
    assert "img/a.jpg\t" in _map(prj).read_text()


def test_stage_from_env(prj: Bin):
    res = prj.run("static", "hash", "generate", env={"POCKET_DEPLOY_STAGE": STAGE})
    assert res.returncode == 0, res.stderr
    assert _map(prj).is_file()


def test_missing_stage_is_usage_error(prj: Bin):
    res = prj.run("static", "hash", "generate")
    assert res.returncode == 2
    assert "--stage <STAGE>" in res.stderr
    assert not _map(prj).exists()


def test_unknown_option_is_usage_error(prj: Bin):
    res = prj.run("static", "hash", "generate", "--stage", STAGE, "--nope")
    assert res.returncode == 2
    assert "unexpected argument '--nope'" in res.stderr


def test_pocket_toml_is_found_from_subdirectory(prj: Bin):
    res = prj.run(
        "static", "hash", "generate", "--stage", STAGE, cwd=prj.root / "data" / "img"
    )
    assert res.returncode == 0, res.stderr
    # map は pocket.toml の dir からの相対 path に書く (実行した dir ではない)
    assert _map(prj).is_file()
    assert not (prj.root / "data" / "img" / "pocket_static").exists()


def test_error_exit_code_and_format(prj: Bin, tmp_path: Path):
    outside = tmp_path / "outside"
    outside.mkdir()
    res = prj.run("static", "hash", "generate", "--stage", STAGE, cwd=outside)
    assert res.returncode == 1
    assert res.stdout == ""
    assert res.stderr.startswith("Error: "), res.stderr
    assert "pocket.toml" in res.stderr
    # 設定に無い stage も同じ形で失敗する
    res = prj.run("static", "hash", "generate", "--stage", "nope")
    assert res.returncode == 1
    assert res.stderr.startswith("Error: "), res.stderr


def test_version_matches_package(pocket_rs_bin):
    """CLI の版は runtime package の版と揃える (リリースは同じ tag)"""
    rs = subprocess.run(  # noqa: S603 shell=False + 制御された引数
        [str(pocket_rs_bin), "version"], capture_output=True, text=True
    )
    assert rs.returncode == 0, rs.stderr
    assert rs.stdout.strip() == version("magic-pocket")
