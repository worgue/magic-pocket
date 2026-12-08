from __future__ import annotations

import os
from typing import Any

from ..general_context import GeneralContext
from ..runtime import (
    get_context,
    set_envs_from_aws_resources,
    set_envs_from_secrets,
)
from .checks import register_origin_verify_middleware_check
from .utils import resolve_django_context


def set_envs():
    set_envs_from_resources()
    set_envs_from_secrets()
    # secret の env が入った後で登録する (検査そのものは Django の check の時に走る)
    register_origin_verify_middleware_check()


def add_or_append_env(key: str, value: str):
    if key not in os.environ:
        os.environ[key] = value
    else:
        os.environ[key] += "," + value


def set_envs_from_resources(stage: str | None = None):
    stage = stage or os.environ.get("POCKET_STAGE")
    if not stage:
        return
    set_envs_from_aws_resources(stage)
    add_or_append_env("ALLOWED_HOSTS", os.environ["POCKET_HOSTS"])
    # CloudFront ドメインを ALLOWED_HOSTS / CSRF_TRUSTED_ORIGINS に追加
    context = get_context(stage=stage)
    if context.cloudfront:
        add_or_append_env("ALLOWED_HOSTS", ".cloudfront.net")
        add_or_append_env("CSRF_TRUSTED_ORIGINS", "https://*.cloudfront.net")
        for _name, cf_ctx in context.cloudfront.items():
            if cf_ctx.domain:
                add_or_append_env("ALLOWED_HOSTS", cf_ctx.domain)
                add_or_append_env("CSRF_TRUSTED_ORIGINS", f"https://{cf_ctx.domain}")


def get_django_settings(
    stage: str | None = None,
) -> dict[str, Any]:
    stage = stage or os.environ.get("POCKET_STAGE")
    general_context = GeneralContext.from_toml()
    if not stage:
        return resolve_django_context(general_context, None).settings
    context = get_context(stage=stage)
    django_context = resolve_django_context(general_context, context)
    result = dict(django_context.settings)
    # CloudFront の API ルートがある場合、X-Forwarded-Host を有効化
    has_lambda_route = any(
        cf_ctx.has_lambda_route for cf_ctx in context.cloudfront.values()
    )
    if has_lambda_route:
        result.setdefault("USE_X_FORWARDED_HOST", True)
    return result
