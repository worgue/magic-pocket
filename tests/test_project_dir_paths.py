"""`managed_assets` の相対パスの基準が pocket.toml のディレクトリであること。

pocket.toml は cwd から上方向に探すので、下位ディレクトリ (例: `frontend/`) からでも
設定は読める。ここでは cwd を下位ディレクトリにして基準を確かめる。
"""

from __future__ import annotations

from pathlib import Path

import pytest

from pocket.context import Context

TOML = """
[general]
region = "ap-northeast-1"
project_name = "paths"
stages = ["dev"]

[s3]

[cloudfront.web]
managed_assets = "assets"

[[cloudfront.web.routes]]
is_default = true
origin_path = "/spa"
build = { dir = "out", cmd = "mkdir -p out && touch out/index.html" }
"""


@pytest.fixture
def project(tmp_path, monkeypatch) -> Path:
    """pocket.toml のある project に、cwd を下位ディレクトリ frontend/ にして入る"""
    root = tmp_path / "prj"
    (root / "frontend").mkdir(parents=True)
    (root / "pocket.toml").write_text(TOML)
    (root / "pyproject.toml").write_text('[project]\nname = "paths"\n')
    (root / "Dockerfile").write_text("FROM scratch\n")
    monkeypatch.chdir(root / "frontend")
    return root


def test_managed_asset_files_are_toml_relative(project):
    (project / "assets/default").mkdir(parents=True)
    (project / "assets/default/robots.txt").write_text("")
    context = Context.from_toml(stage="dev")
    assert context.cloudfront["web"].managed_asset_files == ["robots.txt"]
