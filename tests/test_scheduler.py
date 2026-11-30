import json

import pytest
from moto import mock_aws

from pocket.context import Context
from pocket.settings import (
    DjangoManagementScheduleEntry,
    LambdaScheduleEntry,
    Scheduler,
    Settings,
)


@mock_aws
def test_scheduler_dev_loads_global_schedules(use_toml):
    use_toml("tests/data/toml/scheduler.toml")
    context = Context.from_toml(stage="dev")
    assert context.scheduler
    scheduler = context.scheduler["main"]
    keys = [e.key for e in scheduler.schedules]
    assert sorted(keys) == ["cleanup", "daily_digest", "rotate_logs"]
    by_key = {e.key: e for e in scheduler.schedules}
    rotate = by_key["rotate_logs"]
    assert rotate.schedule_expression == "rate(1 hour)"
    assert rotate.scheduler == "pocket.lambda_scheduler"
    assert rotate.handler == "worker"
    assert json.loads(rotate.input_json) == {"task": "rotate_logs"}
    assert rotate.yaml_key == "RotateLogs"
    assert rotate.name == "dev-testprj-pocket-rotate-logs"
    digest = by_key["daily_digest"]
    assert digest.schedule_expression == "cron(0 18 * * ? *)"
    assert digest.is_django_management
    assert json.loads(digest.input_json) == {"manage": "send_daily_digest --verbose"}
    cleanup = by_key["cleanup"]
    assert cleanup.is_sqs
    assert not cleanup.is_django_management
    assert cleanup.handler == "sqsworker"
    assert json.loads(cleanup.input_json) == {
        "command": "clearsessions",
        "args": [],
        "kwargs": {},
    }


@mock_aws
def test_scheduler_prod_deep_merges_overrides(use_toml):
    """prod では rotate_logs の rate が上書きされ、month_end が追加される"""
    use_toml("tests/data/toml/scheduler.toml")
    context = Context.from_toml(stage="prod")
    assert context.scheduler
    by_key = {e.key: e for e in context.scheduler["main"].schedules}
    assert sorted(by_key) == ["cleanup", "daily_digest", "month_end", "rotate_logs"]
    assert by_key["rotate_logs"].schedule_expression == "rate(10 minutes)"
    # daily_digest はグローバル定義のままマージされる
    assert by_key["daily_digest"].is_django_management
    month_end = by_key["month_end"]
    assert month_end.is_django_management
    assert json.loads(month_end.input_json) == {"manage": "send_monthly_invoice"}


@mock_aws
def test_scheduler_invoked_function_arns(use_toml):
    use_toml("tests/data/toml/scheduler.toml")
    context = Context.from_toml(stage="dev")
    assert context.scheduler
    scheduler = context.scheduler["main"]
    arns = scheduler.invoked_function_arns
    assert any("management" in arn for arn in arns)
    assert any("worker" in arn for arn in arns)
    # sqs_scheduler の handler は Lambda を直接 invoke しないので含まれない
    assert not any("sqsworker" in arn for arn in arns)
    [queue_arn] = scheduler.sqs_queue_arns
    assert queue_arn.endswith(":${AWS::AccountId}:dev-testprj-pocket-main-sqsworker")


def test_lambda_schedule_entry_requires_cron_or_rate():
    with pytest.raises(ValueError, match="exactly one of cron / rate"):
        LambdaScheduleEntry.model_validate({"handler": "worker"})
    with pytest.raises(ValueError, match="exactly one of cron / rate"):
        LambdaScheduleEntry.model_validate(
            {"handler": "worker", "cron": "0 * * * ? *", "rate": "1 hour"}
        )


def test_django_management_entry_requires_non_empty_manage():
    with pytest.raises(ValueError, match="non-empty"):
        DjangoManagementScheduleEntry.model_validate(
            {
                "scheduler": "pocket.django.management_lambda_scheduler",
                "rate": "1 day",
                "handler": "management",
                "manage": "   ",
            }
        )


def test_scheduler_default_scheduler_field_is_lambda():
    """scheduler フィールドを省略すると lambda_scheduler になる"""
    s = Scheduler.model_validate(
        {
            "schedules": {
                "hourly": {"rate": "1 hour", "handler": "worker"},
            }
        }
    )
    entry = s.schedules["hourly"]
    assert isinstance(entry, LambdaScheduleEntry)
    assert entry.scheduler == "pocket.lambda_scheduler"


def test_scheduler_unknown_handler_rejected(use_toml):
    """schedule entry が存在しない handler を参照するとエラー"""
    use_toml("tests/data/toml/scheduler.toml")
    # 直接 Settings を組んで負例を作る
    with pytest.raises(ValueError, match="handler 'no_such_handler' がありません"):
        Settings.model_validate(
            {
                "stage": "dev",
                "general": {
                    "region": "ap-southeast-1",
                    "project_name": "testprj",
                    "stages": ["dev"],
                },
                "s3": {},
                "container": {
                    "main": {
                        "dockerfile_path": "tests/sampleprj/Dockerfile",
                        "handlers": {
                            "worker": {
                                "command": "pocket.lambda_handlers.worker_handler",
                            },
                        },
                    }
                },
                "scheduler": {
                    "schedules": {
                        "ghost": {"rate": "1 hour", "handler": "main.no_such_handler"},
                    }
                },
            }
        )


def test_django_management_requires_management_handler():
    """django_management scheduler は management_command_handler を要求する"""
    with pytest.raises(ValueError, match="management_command_handler"):
        Settings.model_validate(
            {
                "stage": "dev",
                "general": {
                    "region": "ap-southeast-1",
                    "project_name": "testprj",
                    "stages": ["dev"],
                },
                "s3": {},
                "container": {
                    "main": {
                        "dockerfile_path": "tests/sampleprj/Dockerfile",
                        "handlers": {
                            "worker": {
                                "command": "pocket.lambda_handlers.worker_handler",
                            },
                        },
                    }
                },
                "scheduler": {
                    "schedules": {
                        "nightly": {
                            "scheduler": "pocket.django.management_lambda_scheduler",
                            "cron": "0 18 * * ? *",
                            "handler": "main.worker",
                            "manage": "send_daily_digest",
                        },
                    }
                },
            }
        )


@mock_aws
def test_sqs_scheduler_requires_handler_with_sqs():
    """sqs_scheduler は対象 handler に sqs 設定を要求する"""
    with pytest.raises(ValueError, match="to have sqs configured"):
        Settings.model_validate(
            {
                "stage": "dev",
                "general": {
                    "region": "ap-southeast-1",
                    "project_name": "testprj",
                    "stages": ["dev"],
                },
                "s3": {},
                "container": {
                    "main": {
                        "dockerfile_path": "tests/sampleprj/Dockerfile",
                        "handlers": {
                            "worker": {
                                "command": "pocket.lambda_handlers.worker_handler",
                            },
                        },
                    }
                },
                "scheduler": {
                    "schedules": {
                        "cleanup": {
                            "scheduler": "pocket.sqs_scheduler",
                            "rate": "15 minutes",
                            "handler": "main.worker",
                            "message": {"command": "clearsessions"},
                        },
                    }
                },
            }
        )


def test_management_handler_manage_branch_source():
    """management_command_handler の manage 分岐がソースに含まれていること。

    pocket.django.lambda_handlers は Django app の起動を伴うため
    ユニットテストでは直接 import できない。代わりに source を読んで、
    manage キー → shlex.split + call_command の経路が存在することを確認する。
    """
    from pathlib import Path

    src = Path("pocket/django/lambda_handlers.py").read_text()
    assert '"manage" in event' in src
    assert "shlex.split" in src
    assert "call_command(*tokens)" in src
