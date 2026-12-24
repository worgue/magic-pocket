import os

import boto3
import pytest
from botocore.exceptions import ClientError
from moto import mock_aws

import pocket.runtime as runtime
from pocket.context import Context
from pocket.django.runtime import get_django_settings
from pocket.runtime import _pocket_secret_to_envs, get_secrets, refresh_dsql_token
from pocket.settings import ManagedSecretSpec, Settings


@mock_aws
def test_secrets(use_toml):
    use_toml("tests/data/toml/default.toml")
    settings = Settings.from_toml(stage="dev")
    client = boto3.client("secretsmanager", region_name=settings.region)
    client.create_secret(
        Name="pocket/dev-testprj/DATABASE_URL",
        SecretString="postgres://localhost:5432",
    )
    print(get_secrets("dev"))


def test_django_settings(use_toml):
    use_toml("tests/data/toml/default.toml")
    assert {
        "TEST_NESTED": {"first": {"second": {"third": {"NAME": "key"}}}}
    } == get_django_settings("dev")


def test_refresh_dsql_token_no_endpoint(monkeypatch):
    monkeypatch.delenv("POCKET_DSQL_ENDPOINT", raising=False)
    monkeypatch.delenv("POCKET_DSQL_REGION", raising=False)
    monkeypatch.delenv("POCKET_DSQL_TOKEN", raising=False)
    assert refresh_dsql_token() is None
    assert "POCKET_DSQL_TOKEN" not in os.environ


def test_refresh_dsql_token_regenerates(monkeypatch):
    monkeypatch.setenv("POCKET_DSQL_ENDPOINT", "abc.dsql.ap-northeast-1.on.aws")
    monkeypatch.setenv("POCKET_DSQL_REGION", "ap-northeast-1")
    monkeypatch.setenv("POCKET_DSQL_TOKEN", "old-token")

    calls = {}

    class FakeDsqlClient:
        def generate_db_connect_admin_auth_token(self, endpoint, region):
            calls["token_args"] = (endpoint, region)
            return "fresh-token"

    def fake_client(service, region_name=None):
        calls["service"] = service
        calls["region_name"] = region_name
        return FakeDsqlClient()

    monkeypatch.setattr(runtime.boto3, "client", fake_client)

    token = refresh_dsql_token()
    assert token == "fresh-token"
    assert os.environ["POCKET_DSQL_TOKEN"] == "fresh-token"
    assert calls["service"] == "dsql"
    assert calls["region_name"] == "ap-northeast-1"
    assert calls["token_args"] == ("abc.dsql.ap-northeast-1.on.aws", "ap-northeast-1")


@pytest.mark.parametrize(
    "access,action",
    [(None, "DbConnectAdmin"), ("connect", "DbConnect")],
)
def test_dsql_token_kind_follows_access_env(monkeypatch, access, action):
    """token の種類は POCKET_DSQL_ACCESS で決まる (初回の生成と refresh の両方)。

    token は手元の署名だけで作られるので、実物の client で Action を確かめる。
    """
    monkeypatch.setenv("AWS_ACCESS_KEY_ID", "testing")
    monkeypatch.setenv("AWS_SECRET_ACCESS_KEY", "testing")
    monkeypatch.setenv("POCKET_DSQL_ENDPOINT", "abc.dsql.ap-northeast-1.on.aws")
    monkeypatch.setenv("POCKET_DSQL_REGION", "ap-northeast-1")
    monkeypatch.setenv("POCKET_DSQL_TOKEN", "old-token")
    if access is None:
        monkeypatch.delenv("POCKET_DSQL_ACCESS", raising=False)
    else:
        monkeypatch.setenv("POCKET_DSQL_ACCESS", access)
    for generate in (runtime._set_dsql_token, refresh_dsql_token):
        token = generate()
        assert token is not None
        assert f"Action={action}&" in token
        assert os.environ["POCKET_DSQL_TOKEN"] == token


class _FakeSqs:
    """GetQueueUrl が決まった error code で失敗する SQS client"""

    class exceptions:
        class QueueDoesNotExist(ClientError):
            pass

    def __init__(self, code: str) -> None:
        self.code = code

    def get_queue_url(self, **kwargs: str):
        response = {"Error": {"Code": self.code, "Message": "denied"}}
        if self.code == "QueueDoesNotExist":
            raise self.exceptions.QueueDoesNotExist(response, "GetQueueUrl")  # type: ignore
        raise ClientError(response, "GetQueueUrl")  # type: ignore


def _queueurls(monkeypatch, code: str, *, is_own: bool):
    data = {
        "general": {
            "region": "ap-northeast-1",
            "project_name": "prj",
            "stages": ["dev"],
        },
        "stage": "dev",
        "container": {
            "web": {
                "dockerfile_path": "Dockerfile",
                "handlers": {
                    "worker": {
                        "command": "app",
                        "sqs": {"dead_letter_alert": {"enabled": False}},
                    }
                },
            }
        },
    }
    context = Context.from_settings(Settings.model_validate(data))
    monkeypatch.setattr(runtime.boto3, "client", lambda service: _FakeSqs(code))
    return runtime._get_queueurls(context.container["web"], is_own=is_own)


@pytest.mark.parametrize("code", ["AccessDenied", "AccessDeniedException"])
def test_queueurl_access_denied_stops_only_for_own_container(monkeypatch, capsys, code):
    """権限不足は、他 container の queue なら警告だけ、自 container なら止める。"""
    assert _queueurls(monkeypatch, code, is_own=False) == {"worker": None}
    captured = capsys.readouterr()
    output = captured.out + captured.err
    assert "dev-prj-pocket-web-worker" in output
    assert code in output
    with pytest.raises(ClientError):
        _queueurls(monkeypatch, code, is_own=True)


@pytest.mark.parametrize("is_own", [True, False])
def test_queueurl_other_errors(monkeypatch, capsys, is_own):
    """queue が無いときは警告して続け、他のエラーは他 container の queue でも止める。

    SQS の権限がまったく無い role には、SQS は queue があっても「無い」と返す。
    """
    assert _queueurls(monkeypatch, "QueueDoesNotExist", is_own=is_own) == {
        "worker": None
    }
    captured = capsys.readouterr()
    assert "dev-prj-pocket-web-worker" in captured.out + captured.err
    with pytest.raises(ClientError):
        _queueurls(monkeypatch, "RequestThrottled", is_own=is_own)


def test_pocket_secret_to_envs_rsa_options_default():
    """rsa_pem_base64 の options 省略時にデフォルトサフィックスが適用されること

    settings.ManagedSecretSpec のコメントおよび Rust 実装と同じ
    _PEM_BASE64 / _PUB_BASE64 が既定 (省略で Lambda init が KeyError になる回帰)。
    """
    spec = ManagedSecretSpec(type="rsa_pem_base64")
    envs = _pocket_secret_to_envs("KEY", {"pem": "p", "pub": "q"}, spec)
    assert envs == {"KEY_PEM_BASE64": "p", "KEY_PUB_BASE64": "q"}


def test_pocket_secret_to_envs_rsa_options_override():
    """options 明示時はその値が使われること"""
    spec = ManagedSecretSpec(
        type="cloudfront_signing_key",
        options={
            "pem_base64_environ_suffix": "_PRIV",
            "pub_base64_environ_suffix": "_PUB",
        },
    )
    envs = _pocket_secret_to_envs("SIGN", {"pem": "p", "pub": "q"}, spec)
    assert envs == {"SIGN_PRIV": "p", "SIGN_PUB": "q"}


def test_set_envs_from_secrets_retries_after_failure(use_toml, monkeypatch):
    """get_secrets が失敗した後の再呼び出しが silent no-op にならないこと

    以前は LOADED フラグを処理前に立てていたため、途中の例外後は
    フラグで即 return し DATABASE_URL 等が未設定のまま進行しえた。
    """
    use_toml("tests/data/toml/default.toml")
    monkeypatch.delenv("POCKET_ENVS_SECRETS_LOADED", raising=False)
    calls = {"n": 0}

    def _fail_once(stage):
        calls["n"] += 1
        if calls["n"] == 1:
            raise RuntimeError("simulated SSM throttling")
        return {"FROM_SECRETS": "ok"}

    monkeypatch.setattr(runtime, "get_secrets", _fail_once)
    monkeypatch.setattr(runtime, "_set_rds_database_url", lambda: None)
    monkeypatch.setattr(runtime, "_set_dsql_token", lambda: None)

    with pytest.raises(RuntimeError, match="simulated"):
        runtime.set_envs_from_secrets(stage="dev")
    assert os.environ.get("POCKET_ENVS_SECRETS_LOADED") != "true"

    runtime.set_envs_from_secrets(stage="dev")
    assert os.environ.get("FROM_SECRETS") == "ok"
    assert os.environ.get("POCKET_ENVS_SECRETS_LOADED") == "true"
