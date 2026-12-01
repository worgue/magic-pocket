import json
import os

import boto3
import pytest
from moto import mock_aws
from pydantic import ValidationError

from pocket.context import Context
from pocket.runtime import _set_rds_database_url
from pocket.settings import Rds as RdsSettings
from pocket.settings import Settings


def test_rds_settings_from_toml(use_toml):
    use_toml("tests/data/toml/rds.toml")
    settings = Settings.from_toml(stage="dev")
    assert settings.rds is not None
    assert settings.rds.vpc is not None
    assert settings.rds.vpc.ref == "main"
    assert settings.rds.min_capacity == 0.5
    assert settings.rds.max_capacity == 2.0


def test_rds_context(use_toml):
    use_toml("tests/data/toml/rds.toml")
    context = Context.from_toml(stage="dev")
    assert context.rds is not None
    assert context.rds.cluster_identifier == "dev-testprj-pocket-aurora"
    assert context.rds.instance_identifier == "dev-testprj-pocket-aurora-1"
    assert context.rds.database_name == "dev_testprj"
    assert context.rds.master_username == "postgres"
    assert context.rds.subnet_group_name == "dev-testprj-pocket-aurora"
    assert context.rds.security_group_name == "dev-testprj-pocket-aurora-rds"
    assert context.rds.region == "ap-northeast-1"
    assert context.rds.vpc is not None
    assert context.rds.vpc.ref == "main"
    assert len(context.rds.vpc.zone_suffixes) == 2


def test_rds_requires_2_azs_when_managed():
    """managed VPC では RDS に最低 2 AZ 必要"""
    with pytest.raises(ValueError, match="at least 2 zone_suffixes"):
        Settings.model_validate(
            {
                "stage": "dev",
                "general": {
                    "region": "ap-northeast-1",
                    "project_name": "testprj",
                    "stages": ["dev"],
                },
                "vpc": {"ref": "main", "zone_suffixes": ["a"]},
                "rds": {"vpc": {"ref": "main", "zone_suffixes": ["a"]}},
                "container": {
                    "main": {
                        "dockerfile_path": "Dockerfile",
                        "vpc": {"ref": "main", "zone_suffixes": ["a"]},
                    }
                },
            }
        )


def test_rds_without_vpc_container_is_allowed_with_advisory(
    tmp_path, monkeypatch, capsys
):
    """VPC 内の container が無くても [rds] / [vpc] を宣言に残せる (撤去の途中)。

    検証では止めず、読み込みのときに 1 回だけ警告する。
    """
    toml = tmp_path / "pocket.toml"
    toml.write_text(
        """
[general]
region = "ap-northeast-1"
project_name = "testprj"
stages = ["dev"]

[vpc]
ref = "main"
zone_suffixes = ["a", "c"]

[rds]
"""
    )
    monkeypatch.chdir(tmp_path)
    settings = Settings.from_toml(stage="dev")
    assert settings.rds is not None and settings.rds.vpc is not None
    assert not settings.container
    err = capsys.readouterr().err
    assert err.count("[rds] を使える VPC 内の container がありません") == 1
    assert "vpc destroy" in err


def test_rds_none_when_not_configured(use_toml):
    """RDS 未設定時は None"""
    use_toml("tests/data/toml/default.toml")
    context = Context.from_toml(stage="dev")
    assert context.rds is None


def test_rds_snapshot_identifier_field():
    """snapshot_identifier が settings/context に正しく伝搬する"""
    settings = Settings.model_validate(
        {
            "stage": "dev",
            "general": {
                "region": "ap-northeast-1",
                "project_name": "testprj",
                "stages": ["dev"],
            },
            "vpc": {"ref": "main", "zone_suffixes": ["a", "c"]},
            "rds": {
                "vpc": {"ref": "main", "zone_suffixes": ["a", "c"]},
                "snapshot_identifier": "myapp-prod-20260410",
            },
            "container": {
                "main": {
                    "dockerfile_path": "Dockerfile",
                    "vpc": {"ref": "main", "zone_suffixes": ["a", "c"]},
                }
            },
        }
    )
    assert settings.rds is not None
    assert settings.rds.snapshot_identifier == "myapp-prod-20260410"
    context = Context.from_settings(settings)
    assert context.rds is not None
    assert context.rds.snapshot_identifier == "myapp-prod-20260410"


def test_rds_snapshot_identifier_default_none():
    """snapshot_identifier 未指定時は None"""
    settings = Settings.model_validate(
        {
            "stage": "dev",
            "general": {
                "region": "ap-northeast-1",
                "project_name": "testprj",
                "stages": ["dev"],
            },
            "vpc": {"ref": "main", "zone_suffixes": ["a", "c"]},
            "rds": {"vpc": {"ref": "main", "zone_suffixes": ["a", "c"]}},
            "container": {
                "main": {
                    "dockerfile_path": "Dockerfile",
                    "vpc": {"ref": "main", "zone_suffixes": ["a", "c"]},
                }
            },
        }
    )
    assert settings.rds is not None
    assert settings.rds.snapshot_identifier is None


def test_rds_database_override():
    """rds.database で DB 名を上書きできること (snapshot 復元で実 DB 名を指す用途)"""
    settings = Settings.model_validate(
        {
            "stage": "dev",
            "general": {
                "region": "ap-northeast-1",
                "project_name": "testprj",
                "stages": ["dev"],
            },
            "vpc": {"ref": "main", "zone_suffixes": ["a", "c"]},
            "rds": {
                "vpc": {"ref": "main", "zone_suffixes": ["a", "c"]},
                "database": "testprj_dev",
            },
            "container": {
                "main": {
                    "dockerfile_path": "Dockerfile",
                    "vpc": {"ref": "main", "zone_suffixes": ["a", "c"]},
                }
            },
        }
    )
    assert settings.rds is not None
    assert settings.rds.database == "testprj_dev"
    context = Context.from_settings(settings)
    assert context.rds is not None
    # 上書き指定時はその値をそのまま採用 (default {stage}_{project} を無視)
    assert context.rds.database_name == "testprj_dev"


def test_rds_database_override_rejected_when_unmanaged():
    """rds.database は managed = false では使えない"""
    with pytest.raises(ValueError, match="database"):
        Settings.model_validate(
            {
                "stage": "dev",
                "general": {
                    "region": "ap-northeast-1",
                    "project_name": "testprj",
                    "stages": ["dev"],
                },
                "rds": {
                    "managed": False,
                    "secret_arn": "arn:aws:secretsmanager:ap-northeast-1:123:secret:db",
                    "security_group_id": "sg-0123456789abcdef0",
                    "database": "somedb",
                },
                "container": {
                    "main": {
                        "dockerfile_path": "Dockerfile",
                    }
                },
            }
        )


def test_rds_unmanaged_mode():
    """managed = false で secret_arn / security_group_id を指定できること"""
    settings = Settings.model_validate(
        {
            "stage": "dev",
            "general": {
                "region": "ap-northeast-1",
                "project_name": "testprj",
                "stages": ["dev"],
            },
            "rds": {
                "managed": False,
                "secret_arn": "arn:aws:secretsmanager:ap-northeast-1:123:secret:my-db",
                "security_group_id": "sg-0123456789abcdef0",
            },
            "container": {
                "main": {
                    "dockerfile_path": "Dockerfile",
                }
            },
        }
    )
    assert settings.rds is not None
    assert not settings.rds.managed
    assert settings.rds.secret_arn is not None
    assert settings.rds.security_group_id is not None
    context = Context.from_settings(settings)
    assert context.rds is not None
    assert not context.rds.managed
    assert context.rds.secret_arn == settings.rds.secret_arn
    assert context.rds.security_group_id == settings.rds.security_group_id
    assert context.rds.vpc is None


def test_rds_unmanaged_requires_managed_false():
    """secret_arn 指定時に managed = false がないとエラー"""
    with pytest.raises(ValueError, match="managed = false"):
        Settings.model_validate(
            {
                "stage": "dev",
                "general": {
                    "region": "ap-northeast-1",
                    "project_name": "testprj",
                    "stages": ["dev"],
                },
                "rds": {
                    "secret_arn": "arn:aws:secretsmanager:ap-northeast-1:123:secret:x",
                    "security_group_id": "sg-xxx",
                },
                "container": {"main": {"dockerfile_path": "Dockerfile"}},
            }
        )


def test_rds_unmanaged_rejects_managed_fields():
    """managed = false で作成系オプションはエラー"""
    with pytest.raises(ValueError, match="managed = false では"):
        Settings.model_validate(
            {
                "stage": "dev",
                "general": {
                    "region": "ap-northeast-1",
                    "project_name": "testprj",
                    "stages": ["dev"],
                },
                "rds": {
                    "managed": False,
                    "secret_arn": "arn:aws:secretsmanager:ap-northeast-1:123:secret:x",
                    "security_group_id": "sg-xxx",
                    "min_capacity": 1.0,
                },
                "container": {"main": {"dockerfile_path": "Dockerfile"}},
            }
        )


def test_rds_unmanaged_requires_secret_arn():
    """managed = false で secret_arn 必須"""
    with pytest.raises(ValueError, match="secret_arn は必須"):
        Settings.model_validate(
            {
                "stage": "dev",
                "general": {
                    "region": "ap-northeast-1",
                    "project_name": "testprj",
                    "stages": ["dev"],
                },
                "rds": {
                    "managed": False,
                    "security_group_id": "sg-xxx",
                },
                "container": {"main": {"dockerfile_path": "Dockerfile"}},
            }
        )


def test_rds_custom_capacity():
    """カスタム min/max capacity の設定"""
    settings = Settings.model_validate(
        {
            "stage": "dev",
            "general": {
                "region": "ap-northeast-1",
                "project_name": "testprj",
                "stages": ["dev"],
            },
            "vpc": {"ref": "main", "zone_suffixes": ["a", "c"]},
            "rds": {
                "vpc": {"ref": "main", "zone_suffixes": ["a", "c"]},
                "min_capacity": 1.0,
                "max_capacity": 4.0,
            },
            "container": {
                "main": {
                    "dockerfile_path": "Dockerfile",
                    "vpc": {"ref": "main", "zone_suffixes": ["a", "c"]},
                }
            },
        }
    )
    assert settings.rds is not None
    assert settings.rds.min_capacity == 1.0
    assert settings.rds.max_capacity == 4.0


def test_rds_resolve_vpc(use_toml):
    """resolve_vpc が rds の vpc を正しく解決する"""
    use_toml("tests/data/toml/rds.toml")
    settings = Settings.from_toml(stage="dev")
    assert settings.rds is not None
    assert settings.rds.vpc is not None
    assert settings.rds.vpc.ref == "main"
    assert settings.rds.vpc.zone_suffixes == ["a", "c"]


def test_rds_check_keys(use_toml):
    """check_keys に rds が含まれること"""
    use_toml("tests/data/toml/rds.toml")
    # エラーなく from_toml できること
    settings = Settings.from_toml(stage="dev")
    assert settings.rds is not None


# --- password_strategy = "static" ---


def test_rds_static_password_strategy_managed_ok():
    """password_strategy=static は managed=true で受理される"""
    rds = RdsSettings.model_validate({"password_strategy": "static"})
    assert rds.managed is True
    assert rds.password_strategy == "static"


def test_rds_static_password_strategy_requires_managed():
    """password_strategy は managed=false では使用できない"""
    with pytest.raises(ValueError, match="password_strategy は managed = true"):
        RdsSettings.model_validate(
            {
                "managed": False,
                "secret_arn": "arn:aws:secretsmanager:ap-northeast-1:1:secret:x",
                "security_group_id": "sg-123",
                "password_strategy": "static",
            }
        )


def test_rds_context_static_secret_name(use_toml):
    """static でも credentials_secret_name が決まる (既定 aws-managed でも常設)"""
    use_toml("tests/data/toml/rds.toml")
    context = Context.from_toml(stage="dev")
    assert context.rds is not None
    assert (
        context.rds.credentials_secret_name == "dev-testprj-pocket-aurora-credentials"
    )


def test_rds_static_secret_store_defaults_sm(use_toml):
    """awscontainer.secrets 未設定なら static の保存先は sm"""
    use_toml("tests/data/toml/rds.toml")
    context = Context.from_toml(stage="dev")
    assert context.rds is not None
    assert context.rds.secret_store == "sm"


def test_rds_static_secret_store_follows_toggle():
    """awscontainer.secrets.store=ssm のとき static の保存先も ssm になる"""
    settings = Settings.model_validate(
        {
            "stage": "dev",
            "general": {
                "region": "ap-northeast-1",
                "project_name": "testprj",
                "stages": ["dev"],
            },
            "vpc": {"ref": "main", "zone_suffixes": ["a", "c"]},
            "rds": {
                "vpc": {"ref": "main", "zone_suffixes": ["a", "c"]},
                "password_strategy": "static",
            },
            "container": {
                "main": {
                    "dockerfile_path": "Dockerfile",
                    "vpc": {"ref": "main", "zone_suffixes": ["a", "c"]},
                    "secrets": {"store": "ssm"},
                }
            },
        }
    )
    context = Context.from_settings(settings)
    assert context.rds is not None
    assert context.rds.secret_store == "ssm"
    assert context.rds.password_strategy == "static"


# --- password_strategy / store の移行 (pocket deploy で自動修正) ---


def _rds_settings_data(rds_extra: dict | None = None) -> dict:
    data: dict = {
        "stage": "dev",
        "general": {
            "region": "ap-northeast-1",
            "project_name": "testprj",
            "stages": ["dev"],
        },
        "vpc": {"ref": "main", "zone_suffixes": ["a", "c"]},
        "rds": {"vpc": {"ref": "main", "zone_suffixes": ["a", "c"]}},
        "container": {
            "main": {
                "dockerfile_path": "Dockerfile",
                "vpc": {"ref": "main", "zone_suffixes": ["a", "c"]},
            }
        },
    }
    if rds_extra:
        data["rds"].update(rds_extra)
    return data


def test_rds_backup_retention_defaults_to_35():
    """AWS 既定の 1 日ではなく pocket 既定の 35 日 (PITR のネイティブ上限) が
    settings/context に載る"""
    settings = Settings.model_validate(_rds_settings_data())
    assert settings.rds is not None
    assert settings.rds.backup.retention_days == 35
    context = Context.from_settings(settings)
    assert context.rds is not None
    assert context.rds.backup_retention_days == 35


def test_rds_backup_retention_override():
    """[rds.backup] retention_days が settings→context へ伝搬する"""
    settings = Settings.model_validate(
        _rds_settings_data({"backup": {"retention_days": 30}})
    )
    assert settings.rds is not None
    assert settings.rds.backup.retention_days == 30
    context = Context.from_settings(settings)
    assert context.rds is not None
    assert context.rds.backup_retention_days == 30


@pytest.mark.parametrize("days", [0, 36])
def test_rds_backup_retention_rejects_out_of_range(days):
    """PITR の保持日数は 1..35 (35 日超は AWS Backup 側の責務)"""
    with pytest.raises(ValidationError):
        Settings.model_validate(
            _rds_settings_data({"backup": {"retention_days": days}})
        )


def test_rds_backup_forbidden_when_unmanaged():
    """managed = false では backup 設定を持てない (既存クラスタ側の管理物)"""
    with pytest.raises(ValidationError, match="backup"):
        RdsSettings.model_validate(
            {
                "managed": False,
                "secret_arn": "arn:aws:secretsmanager:ap-northeast-1:1:secret:x",
                "security_group_id": "sg-123",
                "backup": {"retention_days": 30},
            }
        )


def test_rds_rotation_window_defaults_to_none():
    """未宣言なら pocket は窓に触れない (AWS 既定のまま)"""
    settings = Settings.model_validate(_rds_settings_data())
    context = Context.from_settings(settings)
    assert context.rds is not None
    assert context.rds.rotation_schedule is None
    assert context.rds.rotation_duration is None


def test_rds_rotation_window_propagates_to_context():
    settings = Settings.model_validate(
        _rds_settings_data(
            {"rotation_schedule": "cron(0 15 ? * TUE *)", "rotation_duration": "4h"}
        )
    )
    context = Context.from_settings(settings)
    assert context.rds is not None
    assert context.rds.rotation_schedule == "cron(0 15 ? * TUE *)"
    assert context.rds.rotation_duration == "4h"


@pytest.mark.parametrize(
    "rds_extra",
    [
        {"rotation_schedule": "0 15 ? * TUE *"},  # cron(...) で包んでいない
        {"rotation_schedule": "cron(0 15 ? * TUE *)", "rotation_duration": "4"},
        {"rotation_schedule": "cron(0 15 ? * TUE *)", "rotation_duration": "25h"},
        {"rotation_duration": "4h"},  # schedule 無しの duration
    ],
)
def test_rds_rotation_window_rejects_invalid(rds_extra):
    with pytest.raises(ValidationError):
        Settings.model_validate(_rds_settings_data(rds_extra))


def test_rds_rotation_window_rejected_with_static():
    """static はローテーションしないので窓の宣言はエラー"""
    with pytest.raises(ValidationError, match="rotation_schedule"):
        RdsSettings.model_validate(
            {"password_strategy": "static", "rotation_schedule": "rate(7 days)"}
        )


def test_rds_rotation_window_rejected_when_unmanaged():
    with pytest.raises(ValidationError, match="rotation_schedule"):
        RdsSettings.model_validate(
            {
                "managed": False,
                "secret_arn": "arn:aws:secretsmanager:ap-northeast-1:1:secret:x",
                "security_group_id": "sg-123",
                "rotation_schedule": "rate(7 days)",
            }
        )


def _rds_url_env(monkeypatch, **env: str) -> None:
    for name in (
        "POCKET_RDS_SECRET_STORE",
        "POCKET_RDS_SSM_PARAM",
        "POCKET_RDS_SECRET_ARN",
        "POCKET_RDS_ENDPOINT",
        "POCKET_RDS_PORT",
        "POCKET_RDS_DBNAME",
        "DATABASE_URL",
    ):
        # 終了時に元へ戻るよう、いったん置いてから消す
        monkeypatch.setenv(name, "")
        monkeypatch.delenv(name)
    for name, value in env.items():
        monkeypatch.setenv(name, value)


@mock_aws
def test_set_rds_database_url_with_env_fallback(monkeypatch):
    """secret に host が無い (ManageMasterUserPassword) ときは環境変数で補完する"""
    secret = boto3.client("secretsmanager").create_secret(
        Name="rds", SecretString=json.dumps({"username": "postgres", "password": "p"})
    )
    _rds_url_env(
        monkeypatch,
        POCKET_RDS_SECRET_ARN=secret["ARN"],
        POCKET_RDS_ENDPOINT="db.example",
        POCKET_RDS_PORT="5432",
        POCKET_RDS_DBNAME="app",
    )
    _set_rds_database_url()
    assert os.environ["DATABASE_URL"] == "postgres://postgres:p@db.example:5432/app"


@pytest.mark.parametrize("store", ["sm", "ssm"])
@mock_aws
def test_set_rds_database_url_static(monkeypatch, store):
    """static の認証情報は host / port / dbname を含み、環境変数の補完なしで組める"""
    value = json.dumps(
        {
            "username": "postgres",
            "password": "p",
            "host": "db.example",
            "port": 5432,
            "dbname": "app",
        }
    )
    if store == "sm":
        sm = boto3.client("secretsmanager")
        arn = sm.create_secret(Name="rds", SecretString=value)["ARN"]
        _rds_url_env(monkeypatch, POCKET_RDS_SECRET_ARN=arn)
    else:
        boto3.client("ssm").put_parameter(Name="rds", Value=value, Type="SecureString")
        _rds_url_env(
            monkeypatch, POCKET_RDS_SECRET_STORE="ssm", POCKET_RDS_SSM_PARAM="rds"
        )
    _set_rds_database_url()
    assert os.environ["DATABASE_URL"] == "postgres://postgres:p@db.example:5432/app"
