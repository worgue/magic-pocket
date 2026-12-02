import os
import shutil
import subprocess
from pathlib import Path

import pytest

from pocket import settings
from pocket.runtime import get_context
from pocket.utils import get_hosted_zone_id_from_domain, get_hosted_zones


@pytest.fixture
def use_toml(monkeypatch):
    """テスト用の pocket.toml パスを設定するフィクスチャ"""

    def _use(path: str):
        p = Path(path)
        monkeypatch.setattr("pocket.settings.get_toml_path", lambda: p)
        monkeypatch.setattr("pocket.general_settings.get_toml_path", lambda: p)
        monkeypatch.setattr("pocket.general_context.get_toml_path", lambda: p)

    return _use


@pytest.fixture
def base_settings():
    return settings.Settings.model_validate(
        {
            "stage": "test",
            "general": {
                "region": "ap-southeast-1",
                "project_name": "testprj",
                "stages": ["dev", "prod"],
            },
        }
    )


@pytest.fixture
def aws_settings():
    management_name = "pocket.django.lambda_handlers.management_command_handler"
    return settings.Container.model_validate(
        {
            "dockerfile_path": "Dockerfile",
            "handlers": {
                "wsgi": {"command": "pocket.django.lambda_handlers.wsgi_handler"},
                "management": {"command": management_name},
            },
        }
    )


@pytest.fixture(autouse=True)
def cleaned_cache():
    get_hosted_zones.cache_clear()
    get_hosted_zone_id_from_domain.cache_clear()
    get_context.cache_clear()
    return True


@pytest.fixture(autouse=True)
def aws_test_env(monkeypatch):
    """テストを AWS 環境変数に依存させない (hermetic 化)。

    製品コードには Lambda runtime が `AWS_REGION` を注入する前提で region 未指定の
    boto3 クライアントを作るパスがあり、AWS env の無い環境 (CI runner 等) では
    NoRegionError になる。region を固定し、あわせて dummy credentials を設定して
    moto 外で実 AWS に触れる事故も防ぐ。

    region はこのパスを通すテストが使う tests/data/toml/rds.toml の region に
    合わせる (Lambda runtime では AWS_REGION = デプロイ region になるため)。
    """
    monkeypatch.setenv("AWS_DEFAULT_REGION", "ap-northeast-1")
    monkeypatch.setenv("AWS_ACCESS_KEY_ID", "testing")
    monkeypatch.setenv("AWS_SECRET_ACCESS_KEY", "testing")
    monkeypatch.setenv("AWS_SESSION_TOKEN", "testing")


# --- pocket のバイナリを実行するテスト用 ---
#
# CLI の挙動のテストは Rust 側 (`crates/pocket-cli/src` の `#[cfg(test)]`) にあり、
# AWS の応答はそこで差し替える。pytest からバイナリを実行するのは、プロセスの入口でしか
# 確かめられないこと (tests/test_cli_bin.py) と、runtime と同じ入力を読んだ出力の照合
# (settings / django init) だけで、どれも AWS を呼ばない。

REPO_ROOT = Path(__file__).resolve().parent.parent
# cargo は justfile と同じ script 経由で呼ぶ (開発用 VM の中では 1 本ずつ、
# メモリの上限と実行時間の上限つき)
VM_CARGO = REPO_ROOT / "scripts" / "vm-cargo.sh"


@pytest.fixture(scope="session")
def pocket_rs_bin() -> Path:
    """`cargo build` した pocket のパス。

    cargo が無い環境では skip するが、CI (`CI` 環境変数あり) では失敗にする
    (未実行で緑にしない)。
    """
    if shutil.which("cargo") is None:
        if os.environ.get("CI"):
            pytest.fail("CI に cargo がありません (pocket を build できません)")
        pytest.skip("cargo が無いため pocket のバイナリのテストを skip します")
    subprocess.run(  # noqa: S603 shell=False + 制御された引数
        [str(VM_CARGO), "build", "-p", "magic-pocket-cli-rs"],
        cwd=REPO_ROOT,
        check=True,
        env={**os.environ, "TARGET_GC": "never"},
    )
    target_dir = Path(os.environ.get("CARGO_TARGET_DIR", REPO_ROOT / "target"))
    binary = target_dir / "debug" / "pocket"
    assert binary.is_file(), binary
    return binary


class PocketRs:
    """pocket を、AWS に届かない環境変数で実行する。

    AWS を呼ぶコマンドはここでは実行しない。誤って呼んでも実 AWS に届かないよう、
    credential はダミーに、endpoint は誰も listen していない port にする。
    """

    def __init__(self, binary: Path):
        self.binary = binary
        self.env = {
            **os.environ,
            "AWS_ENDPOINT_URL": "http://127.0.0.1:9",
            "AWS_ACCESS_KEY_ID": "testing",
            "AWS_SECRET_ACCESS_KEY": "testing",
            "AWS_DEFAULT_REGION": "ap-northeast-1",
            "COLUMNS": "500",
        }
        self.env.pop("AWS_SESSION_TOKEN", None)
        self.env.pop("POCKET_DEPLOY_STAGE", None)

    def run(
        self, cwd: Path, *args: str, stdin: str = "", env: dict | None = None
    ) -> subprocess.CompletedProcess[str]:
        return subprocess.run(  # noqa: S603 shell=False + 制御された引数
            [str(self.binary), *args],
            cwd=cwd,
            env={**self.env, **(env or {})},
            capture_output=True,
            text=True,
            input=stdin,
        )


@pytest.fixture
def pocket_rs(pocket_rs_bin) -> PocketRs:
    return PocketRs(pocket_rs_bin)
