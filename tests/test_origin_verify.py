"""origin verify (詐称耐性 client IP + origin 直叩き防止) 関連のテスト。

- pocket.toml schema: [cloudfront.<name>].enable_origin_verify (廃止予定・無効果) と
  handler の apigateway.allow_direct
- context: lambda route があれば managed secret POCKET_ORIGIN_VERIFY_SECRET が自動注入
  され、lambda route に載った handler の API に authorizer の印が付く
- client_ip パーサ: IPv4 / IPv6 / port 付きの各形式
- OriginVerifyMiddleware: no-op / 403 / REMOTE_ADDR 正規化
"""

from __future__ import annotations

from types import SimpleNamespace
from unittest.mock import patch

import pytest
from django.core import checks
from pydantic import ValidationError

from pocket import settings
from pocket.context import (
    ORIGIN_VERIFY_SECRET_KEY,
    Context,
)
from pocket.django import checks as pocket_checks
from pocket.django import runtime as pocket_django_runtime
from pocket.django.client_ip import parse_viewer_ip
from pocket.django.origin_verify import (
    ORIGIN_VERIFY_HEADER_META,
    ORIGIN_VERIFY_SECRET_ENV,
    VIEWER_IP_HEADER_META,
    OriginVerifyMiddleware,
)
from pocket.settings import CloudFront as CloudFrontSettings


# 一致していないと middleware が env から secret を読めない / context の注入キーと
# ずれると検証できない。drift 防止のための明示アサート。
def test_secret_env_name_matches_managed_key():
    assert ORIGIN_VERIFY_SECRET_ENV == ORIGIN_VERIFY_SECRET_KEY


# ---------------------------------------------------------------------------
# settings schema
# ---------------------------------------------------------------------------


def test_enable_origin_verify_defaults_false():
    cf = CloudFrontSettings.model_validate(
        {"routes": [{"is_default": True, "is_spa": True, "origin_path": "/main"}]}
    )
    assert cf.enable_origin_verify is False


def _settings_dict(*, enable: bool, lambda_route: bool) -> dict:
    if lambda_route:
        route = {"type": "lambda", "handler": "main.wsgi", "is_default": True}
    else:
        route = {"is_default": True, "is_spa": True, "origin_path": "/main"}
    return {
        "stage": "dev",
        "general": {
            "region": "ap-northeast-1",
            "project_name": "testprj",
            "stages": ["dev"],
        },
        "s3": {},
        "container": {
            "main": {
                "dockerfile_path": "Dockerfile",
                "handlers": {
                    "wsgi": {
                        "command": "pocket.django.lambda_handlers.wsgi_handler",
                        "apigateway": {},
                    }
                },
            }
        },
        "cloudfront": {"web": {"enable_origin_verify": enable, "routes": [route]}},
    }


def test_enable_origin_verify_requires_lambda_route():
    """lambda origin の無い (S3 のみ) 構成で enable_origin_verify は reject。"""
    data = _settings_dict(enable=True, lambda_route=False)
    with pytest.raises(ValidationError) as exc:
        settings.Settings.model_validate(data)
    assert "lambda route" in str(exc.value)


def test_enable_origin_verify_accepts_lambda_route():
    s = settings.Settings.model_validate(_settings_dict(enable=True, lambda_route=True))
    assert s.cloudfront["web"].enable_origin_verify is True


# ---------------------------------------------------------------------------
# context: managed secret の自動注入
# ---------------------------------------------------------------------------


@pytest.mark.parametrize("enable", [True, False])
def test_context_injects_managed_secret_when_lambda_route_exists(enable):
    """lambda route があれば、enable_origin_verify の値に依らず secret を注入する。"""
    s = settings.Settings.model_validate(
        _settings_dict(enable=enable, lambda_route=True)
    )
    context = Context.from_settings(s)
    assert context.container["main"].shared_secrets is not None
    managed = context.container["main"].shared_secrets.managed
    assert ORIGIN_VERIFY_SECRET_KEY in managed
    assert managed[ORIGIN_VERIFY_SECRET_KEY].type == "origin_verify_secret"
    assert context.cloudfront["web"].enable_origin_verify is True


def test_context_no_managed_secret_without_lambda_route():
    s = settings.Settings.model_validate(
        _settings_dict(enable=False, lambda_route=False)
    )
    context = Context.from_settings(s)
    # secrets を宣言しておらず lambda route も無いので secrets context は作られない
    assert context.container["main"].shared_secrets is None
    assert context.cloudfront["web"].enable_origin_verify is False
    apigw = context.container["main"].handlers["wsgi"].apigateway
    assert apigw is not None
    assert apigw.origin_verify is False
    assert context.container["main"].use_origin_verify is False


def _origin_verify_flags(data: dict) -> tuple[dict[str, bool], bool]:
    context = Context.from_settings(settings.Settings.model_validate(data))
    container = context.container["main"]
    flags = {
        key: handler.apigateway.origin_verify
        for key, handler in container.handlers.items()
        if handler.apigateway is not None
    }
    return flags, container.use_origin_verify


def test_context_protects_only_handlers_on_lambda_route():
    """authorizer は、lambda route に載っていて allow_direct でない handler に付く。"""
    data = _settings_dict(enable=False, lambda_route=True)
    handlers = data["container"]["main"]["handlers"]
    handlers["plain"] = {"command": "app", "apigateway": {}}
    handlers["direct"] = {"command": "app", "apigateway": {"allow_direct": True}}
    data["cloudfront"]["web"]["routes"].append(
        {"type": "lambda", "handler": "main.direct", "path_pattern": "/direct/*"}
    )
    flags, use_origin_verify = _origin_verify_flags(data)
    assert flags == {"wsgi": True, "plain": False, "direct": False}
    assert use_origin_verify is True
    context = Context.from_settings(settings.Settings.model_validate(data))
    assert (
        context.container["main"].origin_verify_function_name
        == "dev-testprj-pocket-origin-verify-main"
    )
    assert (
        context.container["main"].origin_verify_log_group_name
        == "/aws/lambda/dev-testprj-pocket-origin-verify-main"
    )


def test_context_allow_direct_on_every_route_handler_keeps_header():
    """handler が全部 allow_direct でも、cloudfront は secret header を付ける。"""
    data = _settings_dict(enable=False, lambda_route=True)
    data["container"]["main"]["handlers"]["wsgi"]["apigateway"] = {"allow_direct": True}
    flags, use_origin_verify = _origin_verify_flags(data)
    assert flags == {"wsgi": False}
    assert use_origin_verify is False
    context = Context.from_settings(settings.Settings.model_validate(data))
    assert context.cloudfront["web"].enable_origin_verify is True
    assert context.secrets is not None
    assert ORIGIN_VERIFY_SECRET_KEY in context.secrets.managed


# ---------------------------------------------------------------------------
# client_ip パーサ
# ---------------------------------------------------------------------------


@pytest.mark.parametrize(
    "raw,expected",
    [
        ("198.51.100.10", "198.51.100.10"),
        ("198.51.100.10:443", "198.51.100.10"),
        ("2001:db8::1", "2001:db8::1"),
        ("[2001:db8::1]:8080", "2001:db8::1"),
        ("2001:db8::1:60776", "2001:db8::1"),  # CloudFront 非標準 (角括弧なし+port)
        ("  198.51.100.10  ", "198.51.100.10"),
        ("", None),
        ("not-an-ip", None),
        ("999.999.999.999", None),
    ],
)
def test_parse_viewer_ip(raw, expected):
    assert parse_viewer_ip(raw) == expected


# ---------------------------------------------------------------------------
# OriginVerifyMiddleware
# ---------------------------------------------------------------------------


def _ensure_django_configured():
    """403 経路 (HttpResponseForbidden) は Django settings を参照するため、
    未設定なら最小設定で configure する (本番では Django が設定済み)。"""
    from django.conf import settings as dj_settings

    if not dj_settings.configured:
        dj_settings.configure(DEFAULT_CHARSET="utf-8", ALLOWED_HOSTS=["*"])


TEST_SECRET = "a" * 64  # noqa: S105 テスト用ダミー


class _FakeRequest:
    def __init__(self, meta: dict | None = None):
        self.META = meta or {}


def _make_mw(monkeypatch, *, secret: str | None):
    sentinel = object()

    def get_response(request):
        request._reached = sentinel
        return sentinel

    if secret is None:
        monkeypatch.delenv(ORIGIN_VERIFY_SECRET_ENV, raising=False)
    else:
        monkeypatch.setenv(ORIGIN_VERIFY_SECRET_ENV, secret)
    return OriginVerifyMiddleware(get_response), sentinel


def test_mw_noop_when_disabled(monkeypatch):
    """env secret 未設定 (local/dev) → passthrough。REMOTE_ADDR は触らない。"""
    mw, sentinel = _make_mw(monkeypatch, secret=None)
    req = _FakeRequest(
        {
            "REMOTE_ADDR": "10.0.0.1",
            VIEWER_IP_HEADER_META: "198.51.100.10",
        }
    )
    out = mw(req)
    assert out is sentinel
    assert req.META["REMOTE_ADDR"] == "10.0.0.1"


def test_mw_normalizes_remote_addr_when_secret_matches(monkeypatch):
    mw, sentinel = _make_mw(monkeypatch, secret=TEST_SECRET)
    req = _FakeRequest(
        {
            "REMOTE_ADDR": "10.0.0.1",
            ORIGIN_VERIFY_HEADER_META: TEST_SECRET,
            VIEWER_IP_HEADER_META: "198.51.100.10:54321",
        }
    )
    out = mw(req)
    assert out is sentinel
    assert req.META["REMOTE_ADDR"] == "198.51.100.10"


def test_mw_forbids_when_secret_missing(monkeypatch):
    _ensure_django_configured()
    mw, sentinel = _make_mw(monkeypatch, secret=TEST_SECRET)
    req = _FakeRequest({"REMOTE_ADDR": "10.0.0.1"})
    out = mw(req)
    assert out is not sentinel
    assert out.status_code == 403
    assert not hasattr(req, "_reached")


def test_mw_forbids_when_secret_mismatch(monkeypatch):
    _ensure_django_configured()
    mw, sentinel = _make_mw(monkeypatch, secret=TEST_SECRET)
    req = _FakeRequest({ORIGIN_VERIFY_HEADER_META: "b" * 64})
    out = mw(req)
    assert out.status_code == 403


def test_mw_passthrough_when_match_but_no_viewer_ip(monkeypatch):
    """secret 一致だが viewer IP header が無い → REMOTE_ADDR は維持して通す。"""
    mw, sentinel = _make_mw(monkeypatch, secret=TEST_SECRET)
    req = _FakeRequest(
        {"REMOTE_ADDR": "10.0.0.1", ORIGIN_VERIFY_HEADER_META: TEST_SECRET}
    )
    out = mw(req)
    assert out is sentinel
    assert req.META["REMOTE_ADDR"] == "10.0.0.1"


def test_mw_forbids_non_ascii_header_without_500(monkeypatch):
    """非 ASCII のヘッダ値でも TypeError (500) にならず 403 で弾くこと

    Django はヘッダ値を latin-1 decode した str で META に入れるため、
    0x80 以上のバイトを含む直叩きで compare_digest が TypeError を投げていた。
    """
    _ensure_django_configured()
    mw, sentinel = _make_mw(monkeypatch, secret=TEST_SECRET)
    req = _FakeRequest({ORIGIN_VERIFY_HEADER_META: "\xc3\xa9" * 10})
    out = mw(req)
    assert out is not sentinel
    assert out.status_code == 403


# --- system check (pocket.W001): secret があるのに middleware が無い ---


def _check_with(monkeypatch, *, secret: str | None, middleware: list[str] | None):
    if secret is None:
        monkeypatch.delenv(ORIGIN_VERIFY_SECRET_ENV, raising=False)
    else:
        monkeypatch.setenv(ORIGIN_VERIFY_SECRET_ENV, secret)
    fake = (
        SimpleNamespace()
        if middleware is None
        else SimpleNamespace(MIDDLEWARE=middleware)
    )
    with patch.object(pocket_checks, "settings", fake):
        return pocket_checks.check_origin_verify_middleware()


def test_check_warns_when_secret_set_and_middleware_missing(monkeypatch):
    result = _check_with(
        monkeypatch,
        secret=TEST_SECRET,
        middleware=["django.middleware.security.SecurityMiddleware"],
    )
    assert [w.id for w in result] == ["pocket.W001"]
    assert isinstance(result[0], checks.Warning)
    assert pocket_checks.ORIGIN_VERIFY_MIDDLEWARE in result[0].msg
    assert "REMOTE_ADDR" in result[0].msg


def test_check_warns_when_middleware_setting_is_absent(monkeypatch):
    result = _check_with(monkeypatch, secret=TEST_SECRET, middleware=None)
    assert [w.id for w in result] == ["pocket.W001"]


def test_check_silent_when_middleware_present(monkeypatch):
    result = _check_with(
        monkeypatch,
        secret=TEST_SECRET,
        middleware=[
            pocket_checks.ORIGIN_VERIFY_MIDDLEWARE,
            "django.middleware.security.SecurityMiddleware",
        ],
    )
    assert result == []


def test_check_silent_without_secret(monkeypatch):
    """lambda route に載っていない (secret の env が無い) なら middleware は要らない"""
    assert _check_with(monkeypatch, secret=None, middleware=[]) == []
    assert _check_with(monkeypatch, secret="", middleware=[]) == []


def test_set_envs_registers_the_check(monkeypatch):
    """set_envs() が検査を登録する (何度呼んでも登録は 1 つ)"""
    monkeypatch.setattr(pocket_django_runtime, "set_envs_from_resources", lambda: None)
    monkeypatch.setattr(pocket_django_runtime, "set_envs_from_secrets", lambda: None)
    pocket_django_runtime.set_envs()
    pocket_django_runtime.set_envs()
    registered = [
        c
        for c in checks.registry.registry.registered_checks
        if c is pocket_checks.check_origin_verify_middleware
    ]
    assert len(registered) == 1
