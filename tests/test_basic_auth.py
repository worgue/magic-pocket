"""cloudfront.basic_auth (distribution 全体の Basic 認証) のテスト。

- settings: basic_auth 参照と basic_auth_credential options の fail-loud 検証
"""

from __future__ import annotations

import pytest

from pocket.settings import ManagedSecretSpec, Settings

# --- settings バリデーション ---


def _settings_dict(cf_extra: dict, secrets_managed: dict | None):
    data: dict = {
        "stage": "dev",
        "general": {
            "region": "ap-southeast-1",
            "project_name": "testprj",
            "stages": ["dev"],
        },
        "s3": {},
        "cloudfront": {
            "web": {
                "routes": [{"is_default": True, "origin_path": "/main"}],
                **cf_extra,
            }
        },
    }
    if secrets_managed is not None:
        data["container"] = {
            "main": {
                "dockerfile_path": "Dockerfile",
                "handlers": {
                    "wsgi": {"command": "pocket.django.lambda_handlers.wsgi_handler"}
                },
                "secrets": {"managed": secrets_managed},
            }
        }
    return data


_BA_SPEC = {"type": "basic_auth_credential", "options": {"username": "u"}}


def test_basic_auth_requires_awscontainer_secrets():
    with pytest.raises(ValueError, match="not found in container secrets.managed"):
        Settings.model_validate(_settings_dict({"basic_auth": "BA"}, None))


def test_basic_auth_key_must_exist_in_managed():
    with pytest.raises(ValueError, match="not found in container secrets.managed"):
        Settings.model_validate(
            _settings_dict({"basic_auth": "MISSING"}, {"BA": _BA_SPEC})
        )


def test_basic_auth_key_must_be_credential_type():
    """password 等の他 type を参照すると 'user:pass' 形式にならず silent に壊れる"""
    with pytest.raises(ValueError, match="basic_auth_credential"):
        Settings.model_validate(
            _settings_dict({"basic_auth": "BA"}, {"BA": {"type": "password"}})
        )


def test_basic_auth_valid_reference_ok():
    settings = Settings.model_validate(
        _settings_dict({"basic_auth": "BA"}, {"BA": _BA_SPEC})
    )
    assert settings.cloudfront["web"].basic_auth == "BA"


def test_credential_spec_requires_username():
    with pytest.raises(ValueError, match="options.username"):
        ManagedSecretSpec.model_validate({"type": "basic_auth_credential"})


def test_credential_spec_rejects_colon_in_username():
    with pytest.raises(ValueError, match="':'"):
        ManagedSecretSpec.model_validate(
            {"type": "basic_auth_credential", "options": {"username": "a:b"}}
        )


def test_credential_spec_rejects_non_str_password():
    with pytest.raises(ValueError, match="password"):
        ManagedSecretSpec.model_validate(
            {
                "type": "basic_auth_credential",
                "options": {"username": "u", "password": 5},
            }
        )
