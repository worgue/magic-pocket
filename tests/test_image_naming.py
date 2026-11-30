"""ECR repo 名 / image タグの正準導出 (pocket.naming) のテスト。

外部ツールが import して依存する契約なので導出結果を固定し、deploy 側
(ContainerContext.ecr_name) との一致を回帰テストで保証する。
"""

from __future__ import annotations

from moto import mock_aws

import pocket
from pocket.context import Context
from pocket.naming import ecr_image_tag, ecr_repo_name


def test_ecr_repo_name_default():
    assert (
        ecr_repo_name(project="myprj", stage="sandbox", container="main")
        == "sandbox-myprj-pocket-main-lambda"
    )


def test_ecr_repo_name_custom_namespace_and_template():
    assert (
        ecr_repo_name(
            project="myprj",
            stage="dev",
            container="main",
            namespace="ns",
            prefix_template="{project}-{stage}-{namespace}-",
        )
        == "myprj-dev-ns-main-lambda"
    )


def test_ecr_repo_name_explicit_override_wins():
    """[container.main].ecr_name 明示上書きの構成では渡された値がそのまま返る"""
    assert (
        ecr_repo_name(
            project="myprj", stage="dev", container="main", ecr_name="shared-repo"
        )
        == "shared-repo"
    )


def test_ecr_image_tag_is_stage():
    assert ecr_image_tag("sandbox") == "sandbox"


def test_exposed_at_package_root():
    assert pocket.ecr_repo_name is ecr_repo_name
    assert pocket.ecr_image_tag is ecr_image_tag


def _write_toml(tmp_path, extra: str = ""):
    toml_path = tmp_path / "pocket.toml"
    toml_path.write_text(
        f"""
[general]
region = "ap-southeast-1"
project_name = "testprj"
stages = ["dev"]

[container.main]
dockerfile_path = "Dockerfile"
{extra}

[container.main.handlers.wsgi]
command = "pocket.django.lambda_handlers.wsgi_handler"
"""
    )
    return toml_path


@mock_aws
def test_naming_matches_context_derivation(use_toml, tmp_path):
    """naming の導出が deploy 側 (context.ecr_name) と一致すること (drift 回帰)"""
    use_toml(str(_write_toml(tmp_path)))
    context = Context.from_toml(stage="dev")
    assert context.container["main"]
    assert context.container["main"].ecr_name == ecr_repo_name(
        project="testprj", stage="dev", container="main"
    )
