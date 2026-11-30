"""StoredUserSecretStore.read: stored user secret の読み取り (ssm/sm/未 provision)。"""

from __future__ import annotations

import pytest
from botocore.exceptions import ClientError
from pydantic import ValidationError

from pocket import settings
from pocket.context import SecretsContext


def _make_sc(base_settings, store, types: dict):
    user = {k: settings.UserSecretSpec(type=t) for k, t in types.items()}
    secrets = settings.Secrets(store=store, user=user)
    return SecretsContext.from_settings(secrets, base_settings)


class _FakeAws:
    """get_parameter / get_secret_value を返す or NotFound を投げる boto3 stub。"""

    def __init__(self, value: str | None):
        # value=None のとき「未 provision」= NotFound を投げる
        self.value = value

    def get_parameter(self, Name, WithDecryption=False):  # noqa: N803
        if self.value is None:
            raise ClientError({"Error": {"Code": "ParameterNotFound"}}, "GetParameter")
        return {"Parameter": {"Value": self.value}}

    def get_secret_value(self, SecretId):  # noqa: N803
        if self.value is None:
            raise ClientError(
                {"Error": {"Code": "ResourceNotFoundException"}}, "GetSecretValue"
            )
        return {"SecretString": self.value}


# --- StoredUserSecretStore.read ------------------------------------------------


def test_read_user_secret_ssm_returns_value(base_settings, monkeypatch):
    sc = _make_sc(base_settings, "ssm", {"DATABASE_URL": "neon_database_url"})
    monkeypatch.setattr("boto3.client", lambda *a, **k: _FakeAws("postgres://stored"))
    assert sc.user_store.read(sc.user["DATABASE_URL"]) == "postgres://stored"


def test_read_user_secret_sm_returns_value(base_settings, monkeypatch):
    sc = _make_sc(base_settings, "sm", {"DATABASE_URL": "neon_database_url"})
    monkeypatch.setattr("boto3.client", lambda *a, **k: _FakeAws("postgres://sm"))
    assert sc.user_store.read(sc.user["DATABASE_URL"]) == "postgres://sm"


def test_read_user_secret_missing_returns_none(base_settings, monkeypatch):
    sc = _make_sc(base_settings, "ssm", {"DATABASE_URL": "neon_database_url"})
    monkeypatch.setattr("boto3.client", lambda *a, **k: _FakeAws(None))
    assert sc.user_store.read(sc.user["DATABASE_URL"]) is None


# --- run_get_url -------------------------------------------------------------


def test_duplicate_type_config_rejected(base_settings):
    """同一 type の複数宣言は保存パス衝突のため config 構築時に弾かれる
    (旧: url 解決時の曖昧エラーだったが、validator で前倒しに弾く)。"""
    with pytest.raises(ValidationError):
        _make_sc(
            base_settings,
            "ssm",
            {"DB1": "neon_database_url", "DB2": "neon_database_url"},
        )
