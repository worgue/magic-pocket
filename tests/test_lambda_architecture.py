"""platform → Lambda Architectures 導出のテスト (未知の platform の拒否)。

`platform = "linux/arm64"` でビルド・プッシュした arm64 イメージに対し、CFn
テンプレートが Architectures を出さないと Lambda は常に x86_64 で作成され、
起動時に exec format error (Runtime.InvalidEntrypoint) になる (回帰テスト)。
"""

from __future__ import annotations

import pytest
from pydantic import ValidationError

from pocket.settings import Container


def test_unknown_platform_fails_loud():
    """未知の platform 値は settings validation で fail-loud にする

    typo (linux/aarch64 等) を通すと build と Lambda アーキテクチャの不一致が
    起動時エラーまで発覚しない。
    """
    with pytest.raises(ValidationError, match="platform"):
        Container.model_validate(
            {
                "dockerfile_path": "Dockerfile",
                "platform": "linux/aarch64",
                "handlers": {
                    "wsgi": {"command": "pocket.django.lambda_handlers.wsgi_handler"}
                },
            }
        )
