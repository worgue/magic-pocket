"""CloudFront WAF の設定 ([cloudfront.<name>.waf]) と Context のテスト。"""

from __future__ import annotations

import re
from pathlib import Path
from urllib.parse import unquote

import pytest
from pydantic import ValidationError

from pocket.settings import CloudFront as CloudFrontSettings
from pocket.settings import CloudFrontWaf

# ---------------------------------------------------------------------------
# pocket.toml schema
# ---------------------------------------------------------------------------


def test_waf_block_accepts_empty():
    """空の [cloudfront.web.waf] block でも valid (IP allowlist モード既定)。"""
    waf = CloudFrontWaf.model_validate({})
    assert waf.enable_ip_set is True
    assert waf.managed_rule_groups == []


def test_waf_block_accepts_managed_rule_groups():
    waf = CloudFrontWaf.model_validate(
        {"managed_rule_groups": ["AWSManagedRulesCommonRuleSet"]}
    )
    assert waf.managed_rule_groups == ["AWSManagedRulesCommonRuleSet"]


def test_waf_rejects_ip_allow_list_default():
    """toml に IP リテラルを書くと validation error。

    真実源を CLI 一本に絞り、`pocket.toml` と IPSet が二系統で drift する事故を防ぐ。
    """
    with pytest.raises(ValidationError) as exc:
        CloudFrontWaf.model_validate({"ip_allow_list_default": ["203.0.113.0/24"]})
    assert "extra" in str(exc.value).lower() or "forbidden" in str(exc.value).lower()


def test_waf_rejects_unknown_keys():
    with pytest.raises(ValidationError):
        CloudFrontWaf.model_validate({"foo_bar": True})


def test_waf_rejects_no_rule_at_all():
    """enable_ip_set=false + managed_rule_groups=[] は WAF が何もしないので reject。"""
    with pytest.raises(ValidationError) as exc:
        CloudFrontWaf.model_validate({"enable_ip_set": False})
    assert "managed_rule_groups" in str(exc.value)


def test_waf_managed_rules_only_is_valid():
    """enable_ip_set=false でも managed_rule_groups があれば valid。"""
    waf = CloudFrontWaf.model_validate(
        {
            "enable_ip_set": False,
            "managed_rule_groups": ["AWSManagedRulesCommonRuleSet"],
        }
    )
    assert waf.enable_ip_set is False
    assert waf.managed_rule_groups == ["AWSManagedRulesCommonRuleSet"]


def test_cloudfront_settings_with_waf():
    cf = CloudFrontSettings.model_validate(
        {
            "routes": [{"is_default": True, "is_spa": True, "origin_path": "/main"}],
            "waf": {"managed_rule_groups": ["AWSManagedRulesCommonRuleSet"]},
        }
    )
    assert cf.waf is not None
    assert cf.waf.managed_rule_groups == ["AWSManagedRulesCommonRuleSet"]


def test_cloudfront_settings_without_waf_keeps_default_none():
    cf = CloudFrontSettings.model_validate(
        {"routes": [{"is_default": True, "is_spa": True, "origin_path": "/main"}]}
    )
    assert cf.waf is None


# ---------------------------------------------------------------------------
# allow_rules: schema / cross validation / context / template
# ---------------------------------------------------------------------------


def test_waf_allow_rule_accepts_path_only():
    waf = CloudFrontWaf.model_validate({"allow_rules": [{"path": "/api/health"}]})
    assert waf.allow_rules[0].path == "/api/health"
    assert waf.allow_rules[0].header is None


def test_waf_allow_rule_accepts_header_only_and_both():
    waf = CloudFrontWaf.model_validate(
        {
            "allow_rules": [
                {"header": "SMOKE_ALLOW_SECRET"},
                {"path": "/api/health", "header": "SMOKE_ALLOW_SECRET"},
            ]
        }
    )
    assert waf.allow_rules[0].header == "SMOKE_ALLOW_SECRET"
    assert waf.allow_rules[1].path == "/api/health"


def test_waf_allow_rule_rejects_empty_rule():
    with pytest.raises(ValidationError) as exc:
        CloudFrontWaf.model_validate({"allow_rules": [{}]})
    assert "path か header" in str(exc.value)


def test_waf_allow_rule_rejects_relative_path():
    with pytest.raises(ValidationError):
        CloudFrontWaf.model_validate({"allow_rules": [{"path": "api/health"}]})


def test_waf_allow_rule_rejects_mid_wildcard():
    """'*' は末尾 (prefix 一致) のみ。WAFv2 ByteMatch は中間 wildcard 不可。"""
    with pytest.raises(ValidationError):
        CloudFrontWaf.model_validate({"allow_rules": [{"path": "/api/*/health"}]})


def test_waf_allow_rule_rejects_invalid_header_key():
    """header は managed secret のキー名 (EnvStr) なので '-' 等は不可。"""
    with pytest.raises(ValidationError):
        CloudFrontWaf.model_validate({"allow_rules": [{"header": "BAD-KEY"}]})


def _root_settings_dict(*, waf: dict, awscontainer: bool = True) -> dict:
    data: dict = {
        "stage": "dev",
        "general": {
            "region": "ap-northeast-1",
            "project_name": "testprj",
            "stages": ["dev"],
        },
        "s3": {},
        "cloudfront": {
            "web": {
                "routes": [
                    {"is_default": True, "is_spa": True, "origin_path": "/main"}
                ],
                "waf": waf,
            }
        },
    }
    if awscontainer:
        data["container"] = {
            "main": {
                "dockerfile_path": "Dockerfile",
                "handlers": {
                    "wsgi": {
                        "command": "pocket.django.lambda_handlers.wsgi_handler",
                        "apigateway": {},
                    }
                },
            }
        }
    return data


def test_waf_allow_rule_header_requires_awscontainer():
    from pocket import settings

    data = _root_settings_dict(
        waf={"allow_rules": [{"header": "SMOKE_ALLOW_SECRET"}]}, awscontainer=False
    )
    with pytest.raises(ValidationError) as exc:
        settings.Settings.model_validate(data)
    assert "container is required" in str(exc.value)


def test_waf_allow_rule_path_only_works_without_awscontainer():
    from pocket import settings

    data = _root_settings_dict(
        waf={"allow_rules": [{"path": "/api/health"}]}, awscontainer=False
    )
    s = settings.Settings.model_validate(data)
    assert s.cloudfront["web"].waf is not None


def test_waf_allow_rule_header_rejects_declared_secret_collision():
    from pocket import settings

    data = _root_settings_dict(waf={"allow_rules": [{"header": "MY_SECRET"}]})
    data["container"]["main"]["secrets"] = {
        "managed": {"MY_SECRET": {"type": "password"}}
    }
    with pytest.raises(ValidationError) as exc:
        settings.Settings.model_validate(data)
    assert "MY_SECRET" in str(exc.value)


def test_context_injects_waf_allow_secret():
    """header 宣言から managed secret (type=waf_allow_secret) が自動注入される。"""
    from pocket import settings
    from pocket.context import Context

    data = _root_settings_dict(
        waf={"allow_rules": [{"path": "/api/health", "header": "SMOKE_ALLOW_SECRET"}]}
    )
    s = settings.Settings.model_validate(data)
    context = Context.from_settings(s)
    assert context.container["main"] is not None
    assert context.container["main"].shared_secrets is not None
    managed = context.container["main"].shared_secrets.managed
    assert "SMOKE_ALLOW_SECRET" in managed
    assert managed["SMOKE_ALLOW_SECRET"].type == "waf_allow_secret"
    waf_ctx = context.cloudfront["web"].waf
    assert waf_ctx is not None
    assert waf_ctx.header_secret_keys == ["SMOKE_ALLOW_SECRET"]


def test_waf_allow_rule_context_path_match_derivation():
    from pocket.context import CloudFrontWafAllowRuleContext

    exact = CloudFrontWafAllowRuleContext(path="/api/health")
    assert exact.path_positional_constraint == "EXACTLY"
    assert exact.path_search_string == "/api/health"
    prefix = CloudFrontWafAllowRuleContext(path="/api/smoke/*")
    assert prefix.path_positional_constraint == "STARTS_WITH"
    assert prefix.path_search_string == "/api/smoke/"


# ---------------------------------------------------------------------------
# rate_limits (KN1870)
# ---------------------------------------------------------------------------


def test_waf_rate_limit_accepts_minimal_and_full():
    waf = CloudFrontWaf.model_validate({"rate_limits": [{"limit": 1000}]})
    rule = waf.rate_limits[0]
    assert (rule.limit, rule.window_sec, rule.action, rule.path) == (
        1000,
        300,
        "block",
        None,
    )
    waf = CloudFrontWaf.model_validate(
        {
            "rate_limits": [
                {
                    "limit": 30,
                    "window_sec": 60,
                    "action": "count",
                    "path": "/api/auth/*",
                }
            ]
        }
    )
    assert waf.rate_limits[0].path == "/api/auth/*"


@pytest.mark.parametrize(
    "rule, message",
    [
        ({"limit": 9}, "greater than or equal to 10"),
        ({"limit": 100, "window_sec": 90}, "window_sec は 60 / 120 / 300 / 600"),
        ({"limit": 100, "action": "captcha"}, "action"),
        ({"limit": 100, "path": "api/*"}, "path は '/' で始めて"),
        ({"limit": 100, "path": "/api/*/x"}, "'*' は末尾"),
        ({"limit": 100, "path": '/api/"x'}, "使えない文字"),
        ({"limit": 100, "path": "/" + "a" * 200 + "*"}, "200 bytes 以内"),
        ({"limit": 100, "unknown": 1}, "unknown"),
    ],
)
def test_waf_rate_limit_rejects_invalid(rule, message):
    with pytest.raises(ValidationError, match=message):
        CloudFrontWaf.model_validate({"rate_limits": [rule]})


def test_waf_allow_rule_path_rejects_unsafe_chars():
    """allow_rules の path も同じ文字種制限 (YAML への素の埋め込みを守る)。"""
    from pocket.settings import CloudFrontWafAllowRule

    with pytest.raises(ValidationError, match="使えない文字"):
        CloudFrontWafAllowRule.model_validate({"path": "/api/back\\slash"})
    CloudFrontWafAllowRule.model_validate(
        {"path": "/api/v1/items-(a)_b.c~!$&'+,;=:@%*"}
    )


def test_waf_path_length_limit_is_search_string_bytes():
    """'*' を除いた本体が 200 bytes (SearchString の上限) までは通し、超えたら拒否。"""
    from pocket.settings import CloudFrontWafAllowRule

    CloudFrontWafAllowRule.model_validate({"path": "/" + "a" * 199})
    CloudFrontWafAllowRule.model_validate({"path": "/" + "a" * 199 + "*"})
    with pytest.raises(ValidationError, match="200 bytes 以内"):
        CloudFrontWafAllowRule.model_validate({"path": "/" + "a" * 200})


def test_waf_rate_limits_only_is_valid_without_ip_set():
    """IP allowlist 無し + block の rate_limits だけの WebACL を宣言できる。"""
    waf = CloudFrontWaf.model_validate(
        {"enable_ip_set": False, "rate_limits": [{"limit": 1000}]}
    )
    assert waf.managed_rule_groups == []


def test_waf_count_only_rate_limits_rejected_without_other_blocking_rule():
    """count だけでは何も遮断しないので pass-through として拒否する。"""
    with pytest.raises(ValidationError, match='action = "block"'):
        CloudFrontWaf.model_validate(
            {
                "enable_ip_set": False,
                "rate_limits": [{"limit": 1000, "action": "count"}],
            }
        )
    # managed rules があれば count だけでもよい
    CloudFrontWaf.model_validate(
        {
            "enable_ip_set": False,
            "managed_rule_groups": ["AWSManagedRulesCommonRuleSet"],
            "rate_limits": [{"limit": 1000, "action": "count"}],
        }
    )


def test_waf_rate_limits_capped_at_aws_quota():
    with pytest.raises(ValidationError, match="10 件まで"):
        CloudFrontWaf.model_validate({"rate_limits": [{"limit": 100}] * 11})


def test_context_maps_rate_limits():
    from pocket.context import Context
    from pocket.settings import Settings

    data = _root_settings_dict(
        waf={
            "enable_ip_set": False,
            "rate_limits": [
                {"limit": 1000},
                {"limit": 30, "window_sec": 60, "action": "count", "path": "/a/*"},
            ],
        }
    )
    context = Context.from_settings(Settings.model_validate(data))
    waf_ctx = context.cloudfront["web"].waf
    assert waf_ctx is not None
    assert [r.limit for r in waf_ctx.rate_limits] == [1000, 30]
    assert waf_ctx.rate_limits[1].action == "count"
    assert waf_ctx.rate_limits[1].path_positional_constraint == "STARTS_WITH"
    assert waf_ctx.rate_limits[1].path_search_string == "/a/"


# ---------------------------------------------------------------------------
# allow_rules の path で「崩れた書き方」を除く正規表現 (描画済みの template から読む)
# ---------------------------------------------------------------------------

_WAF_TEMPLATE_VECTOR = (
    Path(__file__).parent
    / "data/template_vectors/toml_vectors/cloudfront_full.prod"
    / "waf.prod-cf-web-waf.yaml"
)


@pytest.mark.parametrize(
    ("path", "excluded"),
    [
        ("/api/health", False),
        ("/%61pi/health", False),
        ("/api/v1.2/file.tar.gz", False),
        ("/.well-known/security.txt", False),
        ("/api/..name", False),
        ("/api/%E3%81%82", False),
        ("/api/health/../messages", True),
        ("/messages/../api/health", True),
        ("/api/health/..", True),
        ("/api/./health", True),
        ("/api/health/%2e%2e/messages", True),
        ("/api/health/%252e%252e/messages", True),
        ("/api/health/..%5Cmessages", True),
        ("/api/health/%09", True),
        ("/api/health/%7F", True),
    ],
)
def test_waf_allow_rule_excludes_malformed_path(path: str, excluded: bool):
    """WAF は URL_DECODE を 1 回してから正規表現と比べ、当たれば allow しない。"""
    regexes = set(
        re.findall(r"RegexString: '(.*)'", _WAF_TEMPLATE_VECTOR.read_text("utf-8"))
    )
    assert len(regexes) == 1
    assert bool(re.search(regexes.pop(), unquote(path))) is excluded
