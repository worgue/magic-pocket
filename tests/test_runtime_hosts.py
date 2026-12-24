"""POCKET_HOSTS のカンマ区切り生成のテスト。

POCKET_HOSTS は pocket/django/runtime.py の add_or_append_env でカンマ結合の
ALLOWED_HOSTS に append される。生成側がセパレータなしで join していた
バグの回帰テスト (apigateway 付き handler が 2 つ以上で発火していた)。
"""

import os

import pytest
from botocore.exceptions import ClientError
from moto import mock_aws

from pocket import runtime


def _write_toml(tmp_path):
    toml_path = tmp_path / "pocket.toml"
    toml_path.write_text(
        """
[general]
region = "ap-southeast-1"
project_name = "testprj"
stages = ["dev"]

[container.main]
dockerfile_path = "Dockerfile"

[container.main.handlers.wsgi]
command = "pocket.django.lambda_handlers.wsgi_handler"
"""
    )
    return toml_path


@mock_aws
def test_pocket_hosts_is_comma_separated(use_toml, tmp_path, monkeypatch):
    """複数 handler の host がカンマ区切りで POCKET_HOSTS に入る。"""
    use_toml(str(_write_toml(tmp_path)))
    monkeypatch.setattr(os, "environ", {})
    monkeypatch.setattr(
        runtime,
        "_get_hosts",
        lambda ac: {"wsgi": "a.example.com", "admin": "b.example.com"},
    )
    monkeypatch.setattr(runtime, "_get_queueurls", lambda ac, *, is_own: {})

    runtime.set_envs_from_aws_resources(stage="dev")
    assert os.environ["POCKET_HOSTS"] == "a.example.com,b.example.com"


def test_add_or_append_env_joins_with_comma(monkeypatch):
    """ALLOWED_HOSTS への append はカンマ結合 (POCKET_HOSTS の形式と整合)。"""
    from pocket.django.runtime import add_or_append_env

    monkeypatch.setattr(os, "environ", {})
    add_or_append_env("ALLOWED_HOSTS", "a.example.com,b.example.com")
    assert os.environ["ALLOWED_HOSTS"] == "a.example.com,b.example.com"
    add_or_append_env("ALLOWED_HOSTS", "c.example.com")
    assert os.environ["ALLOWED_HOSTS"] == "a.example.com,b.example.com,c.example.com"


_QUEUES_TOML = """
[general]
region = "ap-southeast-1"
project_name = "testprj"
stages = ["dev"]

[container.api]
dockerfile_path = "Dockerfile"

[container.api.handlers.worker]
command = "app"
sqs = { dead_letter_alert = { enabled = false } }

[container.web]
dockerfile_path = "Dockerfile"

[container.web.handlers.mail]
command = "app"
sqs = { dead_letter_alert = { enabled = false } }

[container.web.handlers.report]
command = "app"
sqs = { dead_letter_alert = { enabled = false } }
"""


class _PartiallyDeniedSqs:
    """denied で終わる名前の queue だけ、GetQueueUrl が権限不足になる SQS client"""

    class exceptions:
        class QueueDoesNotExist(ClientError):
            pass

    def __init__(self, denied: str) -> None:
        self.denied = denied

    def get_queue_url(self, **kwargs: str) -> dict[str, str]:
        name = kwargs["QueueName"]
        if name.endswith(self.denied):
            raise ClientError(
                {"Error": {"Code": "AccessDenied", "Message": "denied"}},
                "GetQueueUrl",
            )
        return {"QueueUrl": f"https://sqs.example.com/{name}"}


def _set_queue_envs(use_toml, tmp_path, monkeypatch, *, denied: str) -> dict[str, str]:
    toml_path = tmp_path / "pocket.toml"
    toml_path.write_text(_QUEUES_TOML)
    use_toml(str(toml_path))
    monkeypatch.setattr(os, "environ", {"POCKET_CONTAINER": "api"})
    monkeypatch.setattr(
        runtime.boto3, "client", lambda *args, **kwargs: _PartiallyDeniedSqs(denied)
    )
    runtime.set_envs_from_aws_resources(stage="dev")
    return {k: v for k, v in os.environ.items() if k.endswith("_QUEUEURL")}


def test_queueurl_of_other_container_is_skipped_when_denied(
    use_toml, tmp_path, monkeypatch
):
    """他 container の権限の無い queue だけが抜け、他の queue の URL は入る。"""
    envs = _set_queue_envs(use_toml, tmp_path, monkeypatch, denied="web-mail")
    assert set(envs) == {
        "POCKET_WORKER_QUEUEURL",
        "POCKET_API_WORKER_QUEUEURL",
        "POCKET_WEB_REPORT_QUEUEURL",
    }


def test_queueurl_of_own_container_must_be_readable(use_toml, tmp_path, monkeypatch):
    """自 container の queue の権限が無ければ、起動を止める。"""
    with pytest.raises(ClientError):
        _set_queue_envs(use_toml, tmp_path, monkeypatch, denied="api-worker")
