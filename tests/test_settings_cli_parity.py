"""`pocket settings` の出力が runtime の `pocket.settings` と一致すること。

代表的な fixture を project dir (pocket.toml + pyproject.toml、必要なら .env) に
置き、Rust 版 CLI の stdout と、runtime の Settings をマスクした JSON をバイト単位で
比べる。pocket のバイナリは tests/conftest.py の fixture が cargo build する。
"""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
from pathlib import Path

import pytest

REPO_ROOT = Path(__file__).resolve().parent.parent

# credential の環境変数 (親プロセスのものを持ち込まない)
_CREDENTIAL_ENV = ("NEON_API_KEY",)

_PY_SETTINGS = """
import json, sys
from pocket.settings import Settings
from pocket.utils import mask_secret_values
settings = Settings.from_toml(stage=sys.argv[1])
print(json.dumps(mask_secret_values(settings.model_dump(mode="json")), indent=2))
"""

CASES = [
    ("tests/data/toml/default.toml", "dev", None),
    ("tests/data/toml/default.toml", "prod", None),
    ("tests/data/toml_vectors/general_full.toml", "prod", None),
    ("tests/data/toml_vectors/general_minimal.toml", "dev", None),
    ("tests/data/toml_vectors/s3_vpc.toml", "shared", None),
    ("tests/data/toml_vectors/container_full.toml", "prod", None),
    ("tests/data/toml_vectors/cloudfront_full.toml", "dev", None),
    ("tests/data/toml_vectors/db_backup.toml", "prod", None),
    ("tests/data/toml_vectors/misc.toml", "dev", None),
    # .env も環境変数の API key も読まない (置いてあっても出力は変わらない)
    (
        "tests/data/toml_vectors/provisioning.toml",
        "dev",
        "NEON_API_KEY=from-dotenv\n",
    ),
    ("example-dsql/pocket.toml", "sandbox", None),
]


def _project(tmp_path: Path, toml: str, dotenv: str | None) -> Path:
    root = tmp_path / "prj"
    root.mkdir()
    shutil.copy(REPO_ROOT / toml, root / "pocket.toml")
    (root / "pyproject.toml").write_text('[project]\nname = "parity-prj"\n')
    if dotenv is not None:
        (root / ".env").write_text(dotenv)
    return root


def _env() -> dict[str, str]:
    env = {
        k: v
        for k, v in os.environ.items()
        if k not in _CREDENTIAL_ENV and k != "POCKET_DEPLOY_STAGE"
    }
    env["NEON_API_KEY"] = "from-env"
    return env


@pytest.mark.parametrize(("toml", "stage", "dotenv"), CASES)
def test_settings_output_matches_runtime(tmp_path, pocket_rs_bin, toml, stage, dotenv):
    root = _project(tmp_path, toml, dotenv)
    env = _env()
    py = subprocess.run(  # noqa: S603 sys.executable + 固定スクリプト
        [sys.executable, "-c", _PY_SETTINGS, stage],
        cwd=root,
        env=env,
        capture_output=True,
        text=True,
    )
    rs = subprocess.run(  # noqa: S603 shell=False + 制御された引数
        [str(pocket_rs_bin), "settings", "--stage", stage],
        cwd=root,
        env=env,
        capture_output=True,
        text=True,
    )
    assert py.returncode == 0, py.stderr
    assert rs.returncode == 0, rs.stderr
    assert rs.stdout == py.stdout
    # API key は設定に載らない (.env も環境変数も読まない)
    assert "from-dotenv" not in py.stdout and "from-env" not in py.stdout
