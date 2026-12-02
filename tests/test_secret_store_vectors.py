"""store に置かれた secret の形を runtime が読めること。

形は tests/data/secret_store_vectors.json にある。CLI (Rust) は同じ vector で
「この形に書く・この形を壊さない」を確かめる
(`crates/pocket-cli/src/deploy/parts/tests/container.rs`)。
両側が同じ vector に合うことで、CLI が書いた secret を Lambda の runtime が
読めることを固定する。
"""

from __future__ import annotations

import json
from pathlib import Path

import boto3
import pytest
from moto import mock_aws

from pocket import secret_store
from pocket.context import Context

VECTOR = json.loads(
    (Path(__file__).parent / "data" / "secret_store_vectors.json").read_text()
)
REGION = VECTOR["region"]


def _place(store: str) -> None:
    """vector の形を store に置く"""
    stored = VECTOR["stored"]
    if store == "sm":
        sm = boto3.client("secretsmanager", region_name=REGION)
        for name, document in VECTOR["sm"].items():
            sm.create_secret(Name=name, SecretString=json.dumps(document))
        sm.create_secret(Name=stored["name"], SecretString=stored["value"])
        return
    ssm = boto3.client("ssm", region_name=REGION)
    for name, value in {**VECTOR["ssm"], stored["name"]: stored["value"]}.items():
        ssm.put_parameter(Name=name, Value=value, Type="SecureString")


@pytest.fixture
def context(tmp_path, monkeypatch, request) -> Context:
    (tmp_path / "pocket.toml").write_text(
        VECTOR["toml"].replace("{store}", request.param)
    )
    monkeypatch.chdir(tmp_path)
    return Context.from_toml(stage=VECTOR["stage"])


@mock_aws
@pytest.mark.parametrize("context", ["sm", "ssm"], indirect=True)
def test_managed_secrets_are_read_from_store(context: Context, request):
    store = request.node.callspec.params["context"]
    _place(store)
    views = [context.secrets] if context.secrets else []
    views += [c.secrets for c in context.container.values() if c.secrets]
    assert {v.pocket_key: v.pocket_store.secrets for v in views} == VECTOR["values"]


@mock_aws
@pytest.mark.parametrize("context", ["sm", "ssm"], indirect=True)
def test_stored_value_is_read_from_store(context: Context, request):
    store = request.node.callspec.params["context"]
    rds = context.rds
    assert rds is not None
    assert rds.credentials_secret_name == VECTOR["stored"]["name"]
    assert rds.secret_store == store
    assert (
        secret_store.read_stored_value(
            rds.credentials_secret_name, rds.secret_store, rds.region
        )
        is None
    )
    _place(store)
    value = secret_store.read_stored_value(
        rds.credentials_secret_name, rds.secret_store, rds.region
    )
    assert value == VECTOR["stored"]["value"]
