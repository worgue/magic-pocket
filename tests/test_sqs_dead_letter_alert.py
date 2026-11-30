"""SQS DLQ アラート (sqs.dead_letter_alert) のテスト (KN1110)。

- 宣言必須 (未宣言は設定ロード時に fail-loud)
- enabled = false は「意図した無監視」として通知リソースを作らず通る
"""

from __future__ import annotations

import pytest
from moto import mock_aws
from pydantic import ValidationError

from pocket import settings
from pocket.context import Context

_TOML_TEMPLATE = """
[general]
region = "ap-northeast-1"
project_name = "testprj"
stages = ["dev"]

[container.main]
dockerfile_path = "Dockerfile"

[container.main.handlers.worker]
command = "app.worker_handler"
timeout = 60
%s
"""


def _write_toml(tmp_path, sqs_line: str):
    toml_path = tmp_path / "pocket.toml"
    toml_path.write_text(_TOML_TEMPLATE % sqs_line)
    return str(toml_path)


def _context(use_toml, tmp_path, sqs_line: str) -> Context:
    use_toml(_write_toml(tmp_path, sqs_line))
    return Context.from_toml(stage="dev")


# ---------------------------------------------------------------------------
# settings: 宣言必須の validator
# ---------------------------------------------------------------------------


def test_sqs_without_dead_letter_alert_is_rejected():
    with pytest.raises(ValidationError, match="dead_letter_alert is required"):
        settings.Sqs.model_validate({})


def test_sqs_without_dead_letter_alert_error_contains_toml_hint():
    """エラーメッセージだけで直せるよう、貼れる TOML 雛形を含む"""
    with pytest.raises(ValidationError, match='dead_letter_alert = { email = "'):
        settings.Sqs.model_validate({})


def test_dead_letter_alert_with_email_is_accepted():
    sqs = settings.Sqs.model_validate(
        {"dead_letter_alert": {"email": "ops@example.com"}}
    )
    assert sqs.dead_letter_alert
    assert sqs.dead_letter_alert.enabled
    assert sqs.dead_letter_alert.email == "ops@example.com"


def test_dead_letter_alert_disabled_is_accepted_without_email():
    sqs = settings.Sqs.model_validate({"dead_letter_alert": {"enabled": False}})
    assert sqs.dead_letter_alert
    assert not sqs.dead_letter_alert.enabled


def test_dead_letter_alert_enabled_without_email_is_rejected():
    with pytest.raises(ValidationError, match="requires email"):
        settings.Sqs.model_validate({"dead_letter_alert": {}})


def test_dead_letter_alert_rejects_unknown_keys():
    with pytest.raises(ValidationError, match="Extra inputs are not permitted"):
        settings.Sqs.model_validate({"dead_letter_alert": {"emai": "ops@example.com"}})


# ---------------------------------------------------------------------------
# context: naming と enabled=false の正規化
# ---------------------------------------------------------------------------


@mock_aws
def test_context_builds_alert_naming(use_toml, tmp_path):
    context = _context(
        use_toml,
        tmp_path,
        'sqs = { dead_letter_alert = { email = "ops@example.com" } }',
    )
    sqs_ctx = context.container["main"].handlers["worker"].sqs
    assert sqs_ctx and sqs_ctx.dead_letter_alert
    assert sqs_ctx.dead_letter_alert.email == "ops@example.com"
    assert sqs_ctx.dead_letter_alert.topic_name == (sqs_ctx.name + "-dead-letter-alert")
    assert sqs_ctx.dead_letter_alert.alarm_name == (sqs_ctx.name + "-dead-letter-alert")


@mock_aws
def test_context_normalizes_disabled_alert_to_none(use_toml, tmp_path):
    context = _context(
        use_toml, tmp_path, "sqs = { dead_letter_alert = { enabled = false } }"
    )
    sqs_ctx = context.container["main"].handlers["worker"].sqs
    assert sqs_ctx and sqs_ctx.dead_letter_alert is None
