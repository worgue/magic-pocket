"""[container.main].ecr_name の上書きテスト。

省略時は resource_prefix + "lambda" を導出し、指定時はその値で上書きされることを
確認する。同一 AWS アカウント内で複数 stage が同じ ECR repo を共有し、build once +
commit-hash 昇格 (再ビルドなし deploy) を成立させるための設定 (Step B)。
"""

from moto import mock_aws

from pocket.context import Context


def _write_toml(tmp_path, awscontainer_body: str):
    """awscontainer を含む最小 pocket.toml を tmp_path に書き、パスを返す。"""
    toml_path = tmp_path / "pocket.toml"
    toml_path.write_text(
        f"""
[general]
region = "ap-southeast-1"
project_name = "testprj"
stages = ["dev"]

[container.main]
dockerfile_path = "Dockerfile"
{awscontainer_body}

[container.main.handlers.wsgi]
command = "pocket.django.lambda_handlers.wsgi_handler"
"""
    )
    return toml_path


@mock_aws
def test_ecr_name_defaults_to_resource_prefix(use_toml, tmp_path):
    """ecr_name 未指定なら resource_prefix + "lambda" が導出される。"""
    use_toml(str(_write_toml(tmp_path, "")))
    context = Context.from_toml(stage="dev")
    assert context.container["main"]
    # prefix_template デフォルト "{stage}-{project}-{namespace}-" + "lambda"
    assert context.container["main"].ecr_name == "dev-testprj-pocket-main-lambda"
    assert context.container["main"].ecr_name_overridden is False


@mock_aws
def test_ecr_name_override(use_toml, tmp_path):
    """[container.main].ecr_name 指定時はその値で上書きされる。"""
    use_toml(str(_write_toml(tmp_path, 'ecr_name = "shared-repo"')))
    context = Context.from_toml(stage="dev")
    assert context.container["main"]
    assert context.container["main"].ecr_name == "shared-repo"
    assert context.container["main"].ecr_name_overridden is True
