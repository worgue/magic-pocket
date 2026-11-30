"""受信口の設定、AWS接続、安全な保存・取り込みの回帰テスト。"""

import json
from unittest import mock

import boto3
import pytest
from moto import mock_aws
from pydantic import ValidationError

from pocket.inbound import Receiver, handler, receipt_id
from pocket.inbound_context import InboundContext, InboundDomainContext
from pocket.permissions import compute_actions
from pocket.settings import Settings


@pytest.fixture
def receiving_settings():
    return Settings.model_validate(
        {
            "stage": "dev",
            "general": {
                "project_name": "receiving",
                "region": "ap-northeast-1",
                "stages": ["dev"],
            },
            "container": {
                "mail": {
                    "dockerfile_path": "Dockerfile",
                    "permissions_boundary": (
                        "arn:aws:iam::123456789012:policy/test-boundary"
                    ),
                    "handlers": {
                        "worker": {
                            "command": "app.mail.worker",
                            "sqs": {"dead_letter_alert": {"email": "ops@example.com"}},
                        }
                    },
                }
            },
            "inbound": {
                "inbox": {
                    "domain": "receive.example.com",
                    "recipients": ["test@receive.example.com"],
                    "handler": "mail.worker",
                    "retention_days": 30,
                    "delivery_alert": {"email": "ops@example.com"},
                }
            },
        }
    )


@pytest.fixture
def inlet(receiving_settings):
    return InboundContext.from_settings("inbox", receiving_settings)


def test_config_rejects_invalid_handlers_and_addresses(receiving_settings):
    for field, value in (
        ("handler", "mail.missing"),
        ("recipients", ["*@receive.example.com"]),
        ("retention_days", 13),
        ("metadata_prefix", "raw/metadata/"),
    ):
        data = receiving_settings.model_dump(exclude_computed_fields=True)
        data["inbound"]["inbox"][field] = value
        with pytest.raises(ValidationError):
            Settings.model_validate(data)


def test_inbound_permissions_separate_bootstrap(receiving_settings):
    actions = compute_actions(receiving_settings)
    assert "ses:CreateReceiptRule" in actions
    assert "ses:SetActiveReceiptRuleSet" not in actions
    assert "ses:SendRawEmail" not in actions


def test_region_and_name_isolation(receiving_settings, inlet):
    assert len(inlet.bucket_name.replace("${AWS::AccountId}", "123456789012")) <= 63
    receiving_settings.general.region = "us-east-1"
    assert (
        InboundContext.from_settings("inbox", receiving_settings).bucket_name
        != inlet.bucket_name
    )
    receiving_settings.general.region = "ap-south-2"
    with pytest.raises(ValueError, match="リージョン"):
        InboundContext.from_settings("inbox", receiving_settings)


@pytest.fixture
def storage():
    with mock_aws():
        s3 = boto3.client("s3", region_name="us-east-1")
        bucket = "inbound-test-bucket"
        s3.create_bucket(Bucket=bucket)
        s3.put_bucket_versioning(
            Bucket=bucket, VersioningConfiguration={"Status": "Enabled"}
        )
        raw = (
            b"From: sender@example.com\r\nTo: different@example.com\r\n"
            b"Subject: test\r\n\r\nbody"
        )
        s3.put_object(Bucket=bucket, Key="raw/message", Body=raw)
        config = {
            "region": "us-east-1",
            "bucket": bucket,
            "topic_arn": "arn:aws:sns:us-east-1:123456789012:inbound",
            "raw_prefix": "raw/",
            "metadata_prefix": "metadata/",
            "import_prefix": "imports/",
            "recipients": ["test@receive.example.com"],
        }
        notification = {
            "notificationType": "Received",
            "mail": {
                "source": "sender@example.com",
                "messageId": "message",
                "destination": ["different@example.com"],
            },
            "receipt": {
                "recipients": config["recipients"],
                "spamVerdict": {"status": "FAIL"},
                "action": {
                    "type": "S3",
                    "bucketName": bucket,
                    "objectKey": "raw/message",
                    "topicArn": config["topic_arn"],
                },
            },
            "futureField": {"preserve": True},
        }
        envelope = {
            "Type": "Notification",
            "TopicArn": config["topic_arn"],
            "MessageId": "sns-1",
            "Message": json.dumps(notification),
        }
        record = {"messageId": "sqs-1", "body": json.dumps(envelope)}
        yield s3, config, record, raw


def test_preserve_full_notification_before_parse_and_retries(storage):
    s3, config, record, raw = storage
    receiver = Receiver("inbox", config=config, s3=s3)
    received = receiver.receive(record)
    assert received.raw == raw
    assert received.metadata["ses"]["receipt"]["spamVerdict"]["status"] == "FAIL"
    assert received.metadata["ses"]["futureField"] == {"preserve": True}
    assert received.metadata["ses"]["mail"]["destination"] != config["recipients"]
    assert received.parse()["Subject"] == "test"
    # 原本のcurrent versionが変わっても初回通知に結び付いた版を読む。
    s3.put_object(Bucket=config["bucket"], Key="raw/message", Body=b"replacement")
    assert receiver.receive(record).raw == raw
    versions = s3.list_object_versions(Bucket=config["bucket"], Prefix="metadata/")[
        "Versions"
    ]
    assert len(versions) == 1


def test_unexpected_notification_cannot_read_other_bucket(storage):
    s3, config, record, _ = storage
    envelope = json.loads(record["body"])
    envelope["TopicArn"] = "other"
    record["body"] = json.dumps(envelope)
    with mock.patch.object(s3, "get_object") as get:
        with pytest.raises(ValueError, match="想定外"):
            Receiver("inbox", config=config, s3=s3).receive(record)
        get.assert_not_called()


def test_partial_batch_failure_and_metadata_survives_processing_failure(
    storage, monkeypatch
):
    s3, config, record, _ = storage
    monkeypatch.setenv("POCKET_INBOUND", json.dumps({"inbox": config}))
    calls = []

    def process(mail):
        calls.append(mail.id)
        raise ValueError("解析失敗")

    result = handler("inbox", process)({"Records": [record]}, None)
    assert result == {"batchItemFailures": [{"itemIdentifier": "sqs-1"}]}
    assert calls == [receipt_id(config["bucket"], "raw/message")]
    assert (
        s3.list_objects_v2(Bucket=config["bucket"], Prefix="metadata/")["KeyCount"] == 1
    )


def test_import_requires_complete_pair_and_hash(storage):
    s3, config, record, raw = storage
    receiver = Receiver("inbox", config=config, s3=s3)
    mail = receiver.receive(record)
    prefix = "imports/" + mail.id + "/"
    s3.put_object(
        Bucket=config["bucket"],
        Key=prefix + "manifest.json",
        Body=json.dumps({"receipt_id": mail.id}).encode(),
    )
    s3.put_object(Bucket=config["bucket"], Key=prefix + "raw.eml", Body=raw)
    with pytest.raises(ValueError, match="一致"):
        receiver.load_import(prefix + "manifest.json")
    s3.put_object(
        Bucket=config["bucket"],
        Key=prefix + "metadata.json",
        Body=json.dumps(mail.metadata).encode(),
    )
    assert receiver.load_import(prefix + "manifest.json").raw == raw
    s3.put_object(Bucket=config["bucket"], Key=prefix + "raw.eml", Body=b"corrupt")
    with pytest.raises(ValueError, match="一致"):
        receiver.load_import(prefix + "manifest.json")


def test_disabled_alert_keeps_stage_inherited_email(receiving_settings):
    alert = receiving_settings.inbound["inbox"].delivery_alert
    disabled = type(alert).model_validate({"email": alert.email, "enabled": False})
    assert not disabled.enabled


@mock_aws
def test_failed_conditional_save_reads_winning_metadata(storage):
    s3, config, record, raw = storage
    receiver = Receiver("inbox", config=config, s3=s3)
    first = receiver.receive(record)
    # 最初の存在確認だけが同時保存前だった状況を作る。
    with mock.patch.object(receiver, "_metadata", side_effect=[None, first.metadata]):
        second = receiver.receive(record)
    assert second.raw == raw
    assert second.id == first.id


def test_setup_notification_is_saved_without_business_processing(storage, monkeypatch):
    s3, config, record, raw = storage
    envelope = json.loads(record["body"])
    notification = json.loads(envelope["Message"])
    key = "raw/AMAZON_SES_SETUP_NOTIFICATION"
    notification["receipt"]["action"]["objectKey"] = key
    notification["receipt"]["recipients"] = ["setup@example.com"]
    envelope["Message"] = json.dumps(notification)
    record["body"] = json.dumps(envelope)
    s3.put_object(Bucket=config["bucket"], Key=key, Body=raw)
    monkeypatch.setenv("POCKET_INBOUND", json.dumps({"inbox": config}))
    process = mock.Mock()
    assert handler("inbox", process)({"Records": [record]}, None) == {
        "batchItemFailures": []
    }
    process.assert_not_called()
    assert (
        s3.list_objects_v2(Bucket=config["bucket"], Prefix="metadata/")["KeyCount"] == 1
    )


def _with_second_inlet(receiving_settings, **overrides):
    """同じdomainを別handlerで受ける2つ目のinboundを足した設定を返す。"""
    data = receiving_settings.model_dump(exclude_computed_fields=True)
    data["container"]["mail"]["handlers"]["billing"] = dict(
        data["container"]["mail"]["handlers"]["worker"], command="app.mail.billing"
    )
    data["inbound"]["billing"] = dict(
        data["inbound"]["inbox"],
        recipients=["billing@receive.example.com"],
        handler="mail.billing",
        **overrides,
    )
    return data


def test_inbounds_on_same_domain_share_one_domain_stack(receiving_settings):
    settings = Settings.model_validate(_with_second_inlet(receiving_settings))
    domains = InboundDomainContext.from_settings(settings)
    assert list(domains) == ["receive.example.com"]
    domain = domains["receive.example.com"]
    assert domain.stack_name.startswith("dev-receiving-")
    assert len(domain.stack_name) <= 128
    # stage が違えば stack も別 (sandbox と dev で共有しない)
    settings.stage = "sandbox"
    settings.general.stages = ["sandbox"]
    other = InboundDomainContext.from_settings(settings)["receive.example.com"]
    assert other.stack_name != domain.stack_name


def test_same_domain_requires_consistent_dns_settings(receiving_settings):
    with pytest.raises(ValidationError, match="揃えて"):
        Settings.model_validate(
            _with_second_inlet(receiving_settings, manage_dns=False)
        )
    data = receiving_settings.model_dump(exclude_computed_fields=True)
    data["inbound"]["inbox"].update(manage_dns=False, hosted_zone_id_override="Z1")
    with pytest.raises(ValidationError, match="hosted_zone_id_override"):
        Settings.model_validate(data)
