"""StoredUserSecretStore.put: 正準名への put (ssm / sm 新規・既存)。"""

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
    """存在確認 (get_parameter/describe_secret) と put を 1 つで扱う boto3 stub。"""

    def __init__(self, exists: bool = False):
        self.exists = exists
        self.puts: list[tuple[str, str]] = []
        self.create_calls: list[str] = []
        self.put_value_calls: list[str] = []

    def get_parameter(self, Name):  # noqa: N803
        if not self.exists:
            raise ClientError({"Error": {"Code": "ParameterNotFound"}}, "GetParameter")
        return {"Parameter": {"Value": "x"}}

    def describe_secret(self, SecretId):  # noqa: N803
        if not self.exists:
            raise ClientError(
                {"Error": {"Code": "ResourceNotFoundException"}}, "DescribeSecret"
            )
        return {"ARN": "x"}

    def put_parameter(self, Name, Value, Type, Overwrite):  # noqa: N803
        self.puts.append((Name, Value))

    def create_secret(self, Name, SecretString, Tags):  # noqa: N803
        if self.exists:
            raise ClientError(
                {"Error": {"Code": "ResourceExistsException"}}, "CreateSecret"
            )
        self.create_calls.append(Name)
        self.puts.append((Name, SecretString))

    def put_secret_value(self, SecretId, SecretString):  # noqa: N803
        self.put_value_calls.append(SecretId)
        self.puts.append((SecretId, SecretString))


# --- StoredUserSecretStore.put -------------------------------------------------


def test_store_user_secret_ssm_put_parameter(base_settings, monkeypatch):
    sc = _make_sc(base_settings, "ssm", {"DATABASE_URL": "neon_database_url"})
    fake = _FakeAws()
    monkeypatch.setattr("boto3.client", lambda *a, **k: fake)
    sc.user_store.put(sc.user["DATABASE_URL"], "postgres://u:p@h:5432/db")
    assert fake.puts == [
        ("/test-testprj-pocket-user/neon_database_url", "postgres://u:p@h:5432/db")
    ]


def test_store_user_secret_sm_create(base_settings, monkeypatch):
    sc = _make_sc(base_settings, "sm", {"DATABASE_URL": "neon_database_url"})
    fake = _FakeAws(exists=False)
    monkeypatch.setattr("boto3.client", lambda *a, **k: fake)
    sc.user_store.put(sc.user["DATABASE_URL"], "url")
    assert fake.create_calls == ["test-testprj-pocket-user/neon_database_url"]
    assert fake.put_value_calls == []


def test_store_user_secret_sm_existing_uses_put_secret_value(
    base_settings, monkeypatch
):
    sc = _make_sc(base_settings, "sm", {"DATABASE_URL": "neon_database_url"})
    fake = _FakeAws(exists=True)
    monkeypatch.setattr("boto3.client", lambda *a, **k: fake)
    sc.user_store.put(sc.user["DATABASE_URL"], "url")
    assert fake.put_value_calls == ["test-testprj-pocket-user/neon_database_url"]
    assert fake.create_calls == []


# --- run_store_url 対象特定 ---------------------------------------------------


def test_run_store_url_duplicate_type_config_is_rejected(base_settings):
    """同一 type の複数宣言は保存パス衝突のため config 構築時に弾かれる。

    (旧: store-url の --key で振り分けていたが、type 基準パスへの移行で廃止。)
    """
    with pytest.raises(ValidationError):
        settings.Secrets(
            store="ssm",
            user={
                "DB1": settings.UserSecretSpec(type="neon_database_url"),
                "DB2": settings.UserSecretSpec(type="neon_database_url"),
            },
        )
