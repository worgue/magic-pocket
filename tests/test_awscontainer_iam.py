"""[container.main.iam] section のテスト。

既定が空であることを確認する (Lambda execution role への注入は template vector が持つ)。
"""

from moto import mock_aws

from pocket.context import Context


def _write_iam_toml(tmp_path, body: str):
    """awscontainer.iam を含む最小 pocket.toml を tmp_path に書き、パスを返す。"""
    toml_path = tmp_path / "pocket.toml"
    toml_path.write_text(
        f"""
[general]
region = "ap-southeast-1"
project_name = "testprj"
stages = ["dev"]

[container.main]
dockerfile_path = "Dockerfile"

[container.main.handlers.wsgi]
command = "pocket.django.lambda_handlers.wsgi_handler"

{body}
"""
    )
    return toml_path


@mock_aws
def test_iam_default_is_empty(use_toml, tmp_path):
    """[container.main.iam] 未指定なら managed_policy_arns / inline_policies が空。"""
    toml_path = _write_iam_toml(tmp_path, "")
    use_toml(str(toml_path))
    context = Context.from_toml(stage="dev")
    assert context.container["main"]
    assert context.container["main"].iam.managed_policy_arns == []
    assert context.container["main"].iam.inline_policies == {}
