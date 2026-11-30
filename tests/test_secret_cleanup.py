"""orphan secret 掃除 (delete_secret_keys) のテスト。

「全削除 → 書き戻し」方式は 2 呼び出しの間で中断すると orphan でない
SECRET_KEY / RSA signing key 等まで喪失する (SSM は復旧不可) ため、
orphan キーのみを対象にした削除であることを検証する。
"""

from __future__ import annotations

import boto3
from moto import mock_aws

from pocket import settings
from pocket.context import SecretsContext

REGION = "ap-southeast-1"


@mock_aws
def test_ssm_delete_secret_keys_only_removes_orphans(base_settings):
    secrets = settings.Secrets(store="ssm")
    sc = SecretsContext.from_settings(secrets, base_settings)
    store = sc.pocket_store
    client = boto3.client("ssm", region_name=REGION)
    prefix = "/%s" % sc.pocket_key
    client.put_parameter(Name=prefix + "/KEEP", Value="v1", Type="SecureString")
    client.put_parameter(Name=prefix + "/ORPHAN", Value="v2", Type="SecureString")
    client.put_parameter(Name=prefix + "/ORPHAN2/pem", Value="v3", Type="SecureString")

    store.delete_secret_keys({"ORPHAN", "ORPHAN2"})

    assert store.secrets == {"KEEP": "v1"}


@mock_aws
def test_sm_delete_secret_keys_rewrites_without_full_delete(base_settings):
    secrets = settings.Secrets(store="sm")
    sc = SecretsContext.from_settings(secrets, base_settings)
    store = sc.pocket_store
    store.update_secrets({"KEEP": "v1", "ORPHAN": "v2"})

    store.delete_secret_keys({"ORPHAN"})

    assert store.secrets == {"KEEP": "v1"}
