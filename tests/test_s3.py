import pytest

from pocket import settings
from pocket.context import S3Context

REGION = "ap-southeast-1"


@pytest.fixture
def base_root_settings():
    return settings.Settings.model_validate(
        {
            "stage": "test",
            "general": {
                "region": REGION,
                "project_name": "testprj",
                "stages": ["test"],
            },
        }
    )


def test_s3_settings_defaults():
    s3 = settings.S3()
    assert s3.versioning is False
    assert s3.lifecycle_rules == []


def test_s3_settings_versioning_and_lifecycle(base_root_settings):
    s3 = settings.S3.model_validate(
        {
            "versioning": True,
            "lifecycle_rules": [
                {
                    "id": "expire-static",
                    "prefix": "static/",
                    "noncurrent_version_expiration_days": 1,
                }
            ],
        }
    )
    ctx = S3Context.from_settings(s3, base_root_settings)
    assert ctx.versioning is True
    assert len(ctx.lifecycle_rules) == 1
    assert ctx.lifecycle_rules[0].id == "expire-static"
    assert ctx.lifecycle_rules[0].prefix == "static/"
    assert ctx.lifecycle_rules[0].noncurrent_version_expiration_days == 1


def test_s3_lifecycle_rule_requires_positive_days():
    with pytest.raises(ValueError):
        settings.S3LifecycleRule(
            id="bad", prefix="x/", noncurrent_version_expiration_days=0
        )


def test_s3_lifecycle_rule_expiration_days(base_root_settings):
    s3 = settings.S3.model_validate(
        {
            "lifecycle_rules": [
                {"id": "trash-expire", "prefix": "trash/", "expiration_days": 30}
            ],
        }
    )
    ctx = S3Context.from_settings(s3, base_root_settings)
    assert ctx.lifecycle_rules[0].expiration_days == 30
    assert ctx.lifecycle_rules[0].noncurrent_version_expiration_days is None


def test_s3_lifecycle_rule_requires_positive_expiration_days():
    with pytest.raises(ValueError):
        settings.S3LifecycleRule(id="bad", prefix="x/", expiration_days=0)


def test_s3_lifecycle_rule_requires_at_least_one_action():
    with pytest.raises(ValueError):
        settings.S3LifecycleRule(id="bad", prefix="x/")


def test_s3_lifecycle_rule_allows_both_actions():
    rule = settings.S3LifecycleRule(
        id="both",
        prefix="x/",
        expiration_days=30,
        noncurrent_version_expiration_days=7,
    )
    assert rule.expiration_days == 30
    assert rule.noncurrent_version_expiration_days == 7
