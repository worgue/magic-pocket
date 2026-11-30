import boto3
from moto import mock_aws

from pocket.context import Context
from pocket.settings import Secrets, Settings, UserSecretSpec


def test_settings_from_toml(use_toml):
    use_toml("tests/data/toml/default.toml")
    settings = Settings.from_toml(stage="dev")
    assert settings.project_name == "testprj"


@mock_aws
def test_secretsmanager(use_toml):
    use_toml("tests/data/toml/default.toml")
    settings = Settings.from_toml(stage="dev")
    client = boto3.client("secretsmanager", region_name=settings.region)
    res = client.create_secret(
        Name="pocket/dev-testprj/DATABASE_URL",
        SecretString="postgres://localhost:5432",
    )
    assert settings.container["main"]
    settings.container["main"].secrets = Secrets(
        user={"DATABASE_URL": UserSecretSpec(name=res["ARN"], store="sm")}
    )
    context = Context.from_settings(settings)
    assert context.container["main"]
    # user secret は shared store view に載る (保存先参照は project 単位)
    assert context.container["main"].shared_secrets
    # user secretはSM経由で直接取得できる
    value = client.get_secret_value(SecretId=res["ARN"])
    assert value["SecretString"] == "postgres://localhost:5432"


def test_context_from_toml_does_not_call_aws(use_toml, monkeypatch):
    """managed secret を宣言した toml でも Context.from_toml が AWS を叩かないこと

    check_entry validator が allowed_sm_resources → pocket_store.arn (SM
    get_secret_value) まで解決していたため、context を組み立てるだけで実 AWS を
    呼んでいた (credential 不在の @mock_aws なしテストが落ちる) 回帰テスト。
    """
    import botocore.client

    def _boom(self, operation_name, api_params):
        raise AssertionError(
            "Context.from_toml が AWS API を呼んだ: %s" % operation_name
        )

    monkeypatch.setattr(botocore.client.BaseClient, "_make_api_call", _boom)
    use_toml("tests/data/toml/awscontainer_pocket_secrets.toml")
    context = Context.from_toml(stage="prod")
    assert context.container["main"]
    assert context.container["main"].secrets
    assert context.container["main"].secrets.managed


@mock_aws
def test_initial_ssm_policy(use_toml):
    use_toml("tests/data/toml/awscontainer_secrets_ssm.toml")
    settings = Settings.from_toml(stage="prod")
    context = Context.from_settings(settings)
    assert context.container["main"]
    assert context.container["main"].secrets
    assert context.container["main"].secrets.store == "ssm"
    # SSMのmanagedなので、allowed_ssm_resourcesにパターンが入る
    assert context.container["main"].secrets.allowed_ssm_resources != []
    # SMリソースはない
    assert context.container["main"].secrets.allowed_sm_resources == []


@mock_aws
def test_neon_none(use_toml):
    use_toml("tests/data/toml/default.toml")
    settings = Settings.from_toml(stage="prod")
    assert not settings.neon
    context = Context.from_settings(settings)
    assert not context.neon


@mock_aws
def test_initial_secretsmanager_policy(use_toml):
    use_toml("tests/data/toml/awscontainer_pocket_secrets.toml")
    context = Context.from_settings(Settings.from_toml(stage="prod"))
    sc = context.container["main"].secrets
    assert sc
    assert sc.allowed_sm_resources == []
    sc.pocket_store.update_secrets({"SECRET_KEY": "value"})
    # 値は cache されるので、書いた後は Context を組み直して読む
    context = Context.from_settings(Settings.from_toml(stage="prod"))
    sc = context.container["main"].secrets
    assert sc
    assert sc.allowed_sm_resources != []


@mock_aws
def test_ssm_pocket_secrets(use_toml):
    use_toml("tests/data/toml/awscontainer_secrets_ssm.toml")
    context = Context.from_settings(Settings.from_toml(stage="prod"))
    sc = context.container["main"].secrets
    assert sc
    values: dict[str, str | dict[str, str]] = {
        "SECRET_KEY": "value",
        "SIGNING": {"pem": "private", "pub": "public"},
    }
    sc.pocket_store.update_secrets(values)
    assert sc.pocket_store.secrets == values
