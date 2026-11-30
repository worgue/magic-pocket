"""[backup] (DB 層の定期バックアップ = AWS Backup plan) のテスト。

エンジン別宣言 ([backup.dsql] / [backup.rds]) の GFS 既定と厳密検証
(対象資源の必須化・rds への cold storage 禁止等)、Context の plan を固定する。
"""

from __future__ import annotations

import pytest
from pydantic import ValidationError

from pocket.context import Context
from pocket.settings import Backup as BackupSettings
from pocket.settings import Settings

REGION = "us-east-1"
DSQL_PLAN = "dev-testprj-pocket-backup-dsql"
RDS_PLAN = "dev-testprj-pocket-backup-rds"
LEGACY_DSQL_PLAN = "dev-testprj-pocket-dsql-backup"  # 0.27 以前の旧形式名
VAULT = "dev-testprj-pocket-backup"
ROLE = "dev-testprj-pocket-backup-role"

RDS_UNMANAGED = {
    "managed": False,
    "secret_arn": "arn:aws:secretsmanager:us-east-1:1:secret:x",
    "security_group_id": "sg-123",
}


def _build_settings(**overrides) -> Settings:
    data: dict = {
        "stage": "dev",
        "general": {
            "region": REGION,
            "project_name": "testprj",
            "stages": ["dev", "prod"],
        },
    }
    data.update(overrides)
    return Settings.model_validate(data)


def test_backup_settings_gfs_tier_defaults():
    """GFS 階層の既定: dsql = daily 35 / weekly 365 / monthly 1095、
    rds = weekly 365 / monthly 1095 (daily は PITR が担うため無い)。

    dsql の長期階層 (weekly / monthly) は 90 日で cold storage へ移す。
    monthly 1095 日はオンデマンドバックアップの既定と同じ (保持ポリシーが
    食い違わない)。
    """
    backup = BackupSettings.model_validate({"dsql": {}, "rds": {}})
    assert backup.deletable is False
    assert backup.timezone == "UTC"
    assert backup.dsql is not None and backup.rds is not None
    # dsql: 3 階層
    assert backup.dsql.daily.cron == "0 3 * * ? *"
    assert backup.dsql.daily.delete_after_days == 35
    assert backup.dsql.daily.cold_storage_after_days == 0
    assert backup.dsql.weekly.cron == "0 4 ? * 1 *"
    assert backup.dsql.weekly.delete_after_days == 365
    assert backup.dsql.weekly.cold_storage_after_days == 90
    assert backup.dsql.monthly.cron == "0 5 1 * ? *"
    assert backup.dsql.monthly.delete_after_days == 1095
    assert backup.dsql.monthly.cold_storage_after_days == 90
    # rds: 2 階層
    assert backup.rds.weekly.delete_after_days == 365
    assert backup.rds.monthly.delete_after_days == 1095


def test_backup_settings_rejects_cold_storage_shorter_than_90_days():
    """AWS Backup の cold storage 最低保持期間 (90 日) を settings で弾く"""
    with pytest.raises(ValidationError, match="cold_storage_after_days"):
        BackupSettings.model_validate(
            {
                "dsql": {
                    "daily": {
                        "cold_storage_after_days": 35,
                        "delete_after_days": 100,
                    }
                }
            }
        )
    # 境界 (35 + 90) は許容される
    backup = BackupSettings.model_validate(
        {"dsql": {"daily": {"cold_storage_after_days": 35, "delete_after_days": 125}}}
    )
    assert backup.dsql is not None
    assert backup.dsql.daily.delete_after_days == 125


def test_backup_settings_strict_rejections():
    """backup 関連は厳密に弾く (silent skip や無視をしない)。

    - [backup] 単体 (エンジン宣言なし)
    - [backup.neon] などスキーマに無いエンジン
    - [backup.rds] への cold_storage_after_days (Aurora は cold storage 非対応)
    - [backup.rds.daily] (daily は PITR の責務)
    """
    with pytest.raises(ValidationError, match="backup.dsql"):
        BackupSettings.model_validate({})
    with pytest.raises(ValidationError, match="neon"):
        BackupSettings.model_validate({"neon": {}})
    with pytest.raises(ValidationError, match="cold_storage_after_days"):
        BackupSettings.model_validate(
            {"rds": {"weekly": {"cold_storage_after_days": 90}}}
        )
    with pytest.raises(ValidationError, match="daily"):
        BackupSettings.model_validate({"rds": {"daily": {}}})


def test_backup_settings_requires_target_resources():
    """宣言したエンジンの資源が stage に無ければエラー (fail-loud)。

    「書いたのに守られていない」を防ぐため、warning ではなく検証で止める。
    """
    with pytest.raises(ValidationError, match=r"backup.dsql.*dsql"):
        _build_settings(backup={"dsql": {}})
    with pytest.raises(ValidationError, match=r"backup.rds.*rds"):
        _build_settings(dsql={}, backup={"rds": {}})
    with pytest.raises(ValidationError, match="managed"):
        _build_settings(rds=RDS_UNMANAGED, backup={"rds": {}})


def test_context_builds_plan_per_engine():
    """宣言されたエンジンごとに plan context が立つ。

    dsql 側 context には dsql plan の参照が渡り、オンデマンド backup の
    保持継承 (最長 = monthly) と deploy_init の警告スキップに使われる。
    """
    rds_kwargs: dict = {
        "vpc": {"ref": "main", "zone_suffixes": ["a", "c"]},
        "container": {
            "main": {
                "dockerfile_path": "Dockerfile",
                "handlers": {},
                "vpc": {"ref": "main", "zone_suffixes": ["a", "c"]},
            }
        },
    }
    context = Context.from_settings(
        _build_settings(
            dsql={},
            rds={"vpc": {"ref": "main", "zone_suffixes": ["a", "c"]}},
            backup={"dsql": {}, "rds": {}},
            **rds_kwargs,
        )
    )
    assert context.backup is not None
    assert context.backup.declared is True
    assert [p.plan_name for p in context.backup.plans] == [DSQL_PLAN, RDS_PLAN]
    dsql_plan = context.backup.plan_for("dsql")
    assert dsql_plan is not None
    assert [r.name for r in dsql_plan.rules] == ["daily", "weekly", "monthly"]
    assert dsql_plan.rules[0].schedule_expression == "cron(0 3 * * ? *)"
    assert dsql_plan.rules[2].cold_storage_after_days == 90
    assert dsql_plan.monthly_delete_after_days == 1095
    rds_plan = context.backup.plan_for("rds")
    assert rds_plan is not None
    assert [r.name for r in rds_plan.rules] == ["weekly", "monthly"]
    assert all(r.cold_storage_after_days == 0 for r in rds_plan.rules)
    assert context.dsql is not None
    assert context.dsql.backup is not None
    assert context.dsql.backup.monthly_delete_after_days == 1095


def test_context_undeclared_is_optin():
    """[backup] 未宣言なら plans は空 (deploy は plan を作らない)。

    context 自体は立つ (destroy が plan の掃除と recovery point の案内を担う
    ため)。cleanup_plan_names は宣言でなく資源の有無から導出する。
    dsql 側の参照は None になり、deploy_init が無防備警告を出す。
    """
    context = Context.from_settings(_build_settings(dsql={}))
    assert context.backup is not None
    assert context.backup.declared is False
    assert context.backup.plans == []
    # 旧形式名 (0.27 以前) も destroy の掃除対象に含める
    assert context.backup.cleanup_plan_names == [DSQL_PLAN, LEGACY_DSQL_PLAN]
    # vault / サービスロールは stage 単位の名前 (account 共有の固定名にしない)。
    # オンデマンド backup / restore が使う dsql 側も同じ名前を指す
    assert context.backup.vault_name == VAULT
    assert context.backup.role_name == ROLE
    assert context.dsql is not None
    assert context.dsql.backup_vault_name == VAULT
    assert context.dsql.backup_role_name == ROLE
    assert context.backup.legacy_plan_names == [LEGACY_DSQL_PLAN]
    assert context.dsql is not None
    assert context.dsql.backup is None


def test_context_none_without_db_target():
    """対象 DB (dsql / managed rds) が無い stage では context を作らない"""
    assert Context.from_settings(_build_settings()).backup is None
    assert Context.from_settings(_build_settings(rds=RDS_UNMANAGED)).backup is None
