"""[iam] external_roles (pocket が IAM role を作らず既存 role を参照する) のテスト。"""

from pocket import settings
from pocket.context import Context
from pocket.permissions import external_role_names


def test_iam_namespace_does_not_affect_managed_roles(base_settings):
    """external_roles でなければ [iam] namespace は role 名に影響しない。"""
    base_settings.dsql = settings.Dsql()
    base_settings.iam.namespace = "platform"
    context = Context.from_settings(base_settings)
    assert context.dsql is not None
    assert context.dsql.backup_role_name == "test-testprj-pocket-backup-role"


def test_external_role_names_lists_all_kinds(base_settings):
    """公開 API: 構成で使わない種別も含めて 4 種を固定の規則で返す。"""
    base_settings.iam.external_roles = True
    base_settings.iam.namespace = "platform"
    assert external_role_names(base_settings) == {
        "lambda": "test-testprj-platform-lambda-role",
        "scheduler": "test-testprj-platform-scheduler-role",
        "codebuild": "test-testprj-platform-codebuild-role",
        "backup": "test-testprj-platform-backup-role",
    }


def test_iam_namespace_changes_only_role_names(base_settings):
    """[iam] namespace は external の role 名だけに効き、他のリソース名は変えない。"""
    base_settings.dsql = settings.Dsql()
    base_settings.iam.external_roles = True
    base_settings.iam.namespace = "platform"
    assert base_settings.external_role_prefix == "test-testprj-platform-"
    assert base_settings.resource_prefix == "test-testprj-pocket-"
    context = Context.from_settings(base_settings)
    assert context.dsql is not None
    assert context.dsql.backup_role_name == "test-testprj-platform-backup-role"
