"""pocket.toml の構成から必要な AWS IAM Action 一覧を算出する。

`docs/permissions/aws.md` のテーブルをコード化したもの。
外部の IAM Role プロビジョニング処理 (GitHub Actions デプロイ用 IAM Role 等) が、
`*:*` を避けて必要最小限の Action を inline policy に組み込めるようにするための
データソース。

## public API

外部ツールが安定して参照できる public API:

- `compute_actions(settings)`: settings から必要 Action を算出する (従来どおり)。
- `action_groups()`: feature group ごとの Action を settings 非依存で名前付きで
  返す。外部ツール側の deploy ロール baseline が magic-pocket の付与群を被覆できて
  いるかを guard する用途を想定。**キー名は安定 (rename しない) ことを保証する**
  ので、`_`-prefixed の内部定数を直接 import せず本関数を使うこと。
"""

from __future__ import annotations

from .settings import Settings

# コア権限（pocket deploy には常に必要）
_CORE_ACTIONS: list[str] = [
    "cloudformation:*",
    "ecr:*",
    "lambda:*",
    "apigateway:*",
    "s3:*",
    "iam:CreateRole",
    "iam:DeleteRole",
    "iam:GetRole",
    "iam:PutRolePolicy",
    "iam:DeleteRolePolicy",
    "iam:AttachRolePolicy",
    "iam:DetachRolePolicy",
    "iam:PassRole",
    "iam:TagRole",
    "iam:UntagRole",
    "iam:ListRoleTags",
    # API で作るロール (CodeBuild / AWS Backup) 削除時の inline policy 列挙
    # (resources/aws/iam_roles.py の delete_role)
    "iam:ListRolePolicies",
    "logs:*",
    "sts:GetCallerIdentity",
]

# secrets.store == "sm" (デフォルト) または container secrets 未設定時
_SM_ACTIONS: list[str] = ["secretsmanager:*"]

# secrets.store == "ssm" 時
# DeleteParameter (単数) は単一パラメータ削除経路 (secret_store.delete_stored_value:
# dsql endpoint の unpublish / migrate-secret-paths の旧パス削除) 用
_SSM_ACTIONS: list[str] = [
    "ssm:GetParameter",
    "ssm:PutParameter",
    "ssm:DeleteParameter",
    "ssm:DeleteParameters",
    "ssm:GetParametersByPath",
]

# [cloudfront.*] が一つ以上ある時
_CLOUDFRONT_ACTIONS: list[str] = [
    "cloudfront:*",
    # cloudfront-keyvaluestore は cloudfront とは別 service prefix のため
    # cloudfront:* ではカバーされない。SPA token gating (require_token) 構成で
    # deploy フローが KVS へ token_secret を書き込む際に必要。
    "cloudfront-keyvaluestore:*",
    "acm:RequestCertificate",
    "acm:DescribeCertificate",
    "acm:DeleteCertificate",
    "route53:ListHostedZones",
    "route53:ChangeResourceRecordSets",
    "route53:GetChange",
]

# [cloudfront.*.waf] が一つ以上ある時
# Deploy 時の CFn 経由作成 + `pocket waf ip ...` CLI の update_ip_set を許可
_WAF_ACTIONS: list[str] = ["wafv2:*"]

# いずれかの container に vpc が設定されている時
_VPC_ACTIONS: list[str] = ["ec2:*"]

# [rds] が設定されている時。
# ssm:* は static master password の SSM パラメータ管理用
# (secrets.store とは独立に rds.py が直接 SSM を読み書きする)
# secretsmanager の 2 つは managed secret のローテーション窓 (rotation_schedule)
# の差分検出と適用用 (同じく secrets.store とは独立)
_RDS_ACTIONS: list[str] = [
    "rds:*",
    "ec2:*SecurityGroup*",
    "ssm:GetParameter",
    "ssm:PutParameter",
    "ssm:DeleteParameter",
    "secretsmanager:DescribeSecret",
    "secretsmanager:RotateSecret",
]

# いずれかの container に vpc.efs が設定されている時
_EFS_ACTIONS: list[str] = ["elasticfilesystem:*"]

# いずれかのハンドラに sqs 設定がある時
_SQS_ACTIONS: list[str] = ["sqs:*"]

# いずれかのハンドラの sqs.dead_letter_alert が enabled の時 (CFn が
# AWS::SNS::Topic / Subscription / AWS::CloudWatch::Alarm を作成し、deploy 後の
# 購読状態チェックが sns API を照会する)
_SQS_ALERT_ACTIONS: list[str] = ["sns:*", "cloudwatch:*"]

# [ses] が設定されている時
_SES_ACTIONS: list[str] = ["ses:SendEmail", "ses:SendRawEmail"]

# いずれかの container が build.backend == "codebuild" (デフォルト) 時
_CODEBUILD_ACTIONS: list[str] = ["codebuild:*"]

# [dsql] が設定されている時 (deploy が cluster create/describe を直接呼ぶ)
_DSQL_ACTIONS: list[str] = ["dsql:*"]

# AWS Backup 系。[dsql] が設定されている時 (オンデマンドバックアップ / restore
# CLI 用)、または [backup] 宣言 + 対象 DB (dsql / managed rds) がある時。
# backup:* にはバックアップデータの削除 (DeleteRecoveryPoint) も含まれるが、
# pocket がデータを消すのは [backup] deletable = true + 利用者の明示確認を
# 経た経路 (`pocket backup cleanup` / destroy の確認) のみ。組織としてデータ
# 削除を禁止したい場合は、role 側で backup:DeleteRecoveryPoint /
# backup:DeleteBackupVault を Deny する (docs/permissions/aws.md 参照)。
# vault の ensure に必要な backup-storage:MountCapsule は CreateBackupVault の
# 必須付随権限 (Resource は * 固定)。サービスロールの ensure と受け渡しは
# core の iam 系 (CreateRole/AttachRolePolicy/PassRole 等) でカバー
# https://docs.aws.amazon.com/aws-backup/latest/devguide/create-a-vault.html
# kms 系は CreateBackupVault が既定の AWS managed key (aws/backup) を vault に
# 紐付ける際、呼び出し元に要求する権限 (欠けると backup:* +
# backup-storage:MountCapsule を満たしていても AccessDenied。KN1054 で実測確認)。
# boto3 の kms client を pocket が直接使うわけではないため、sync テストの
# AST 検知には掛からず、この宣言が唯一のソース
_BACKUP_ACTIONS: list[str] = [
    "backup:*",
    "backup-storage:MountCapsule",
    "kms:CreateGrant",
    "kms:Decrypt",
    "kms:DescribeKey",
    "kms:GenerateDataKey",
    "kms:RetireGrant",
]

# [iam] external_roles = true の時。pocket は role を作らず、deploy 前に既存 role の
# 存在と信頼先を検査する (GetRole / PassRole は core に含まれる)。追加の action は
# 無く、代わりに core の IAM 書き込み (_IAM_ROLE_WRITE_ACTIONS) を外す。group は
# action_groups() のキー名を安定させるため空のまま残す (0.41.0 では policy 照合用の
# GetRolePolicy / ListAttachedRolePolicies が入っていた)
_EXTERNAL_ROLES_ACTIONS: list[str] = []

# external_roles では不要になる core の IAM 系 (role の作成・更新・削除)
_IAM_ROLE_WRITE_ACTIONS: frozenset[str] = frozenset(
    {
        "iam:CreateRole",
        "iam:DeleteRole",
        "iam:PutRolePolicy",
        "iam:DeleteRolePolicy",
        "iam:AttachRolePolicy",
        "iam:DetachRolePolicy",
        "iam:TagRole",
        "iam:UntagRole",
        "iam:ListRoleTags",
        "iam:ListRolePolicies",
    }
)

# [scheduler] が設定されている時 (CFn が AWS::Scheduler::Schedule を作成)
_SCHEDULER_ACTIONS: list[str] = ["scheduler:*"]

# いずれかの container の vpc が外部 VPC 参照 (manage = false) の時。
# deploy_init / destroy が VPC スタックへ consumer タグを付け外しする
# (resourcegroupstaggingapi。IAM service prefix は "tag")
_TAG_ACTIONS: list[str] = ["tag:TagResources", "tag:UntagResources"]


def _effective_secret_stores(settings: Settings) -> set[str]:
    """secrets の実効 store 集合 (グローバル既定 + user secret の per-spec override)"""
    stores: set[str] = set()
    for c in settings.container.values():
        if not c.secrets:
            continue
        stores.add(c.secrets.store)
        for spec in c.secrets.user.values():
            stores.add(spec.store or c.secrets.store)
    return stores


def _uses_ssm(settings: Settings) -> bool:
    return "ssm" in _effective_secret_stores(settings)


def _uses_sm(settings: Settings) -> bool:
    stores = _effective_secret_stores(settings)
    if not stores:
        # secrets 未設定でも従来どおり secretsmanager group を含める (既定挙動維持)
        return True
    return "sm" in stores


def _has_sqs_handler(settings: Settings) -> bool:
    return any(
        h.sqs is not None
        for c in settings.container.values()
        for h in c.handlers.values()
    )


def _has_sqs_alert(settings: Settings) -> bool:
    return any(
        h.sqs is not None
        and h.sqs.dead_letter_alert is not None
        and h.sqs.dead_letter_alert.enabled
        for c in settings.container.values()
        for h in c.handlers.values()
    )


def _has_vpc(settings: Settings) -> bool:
    return any(c.vpc for c in settings.container.values())


def _has_waf(settings: Settings) -> bool:
    return any(cf.waf is not None for cf in settings.cloudfront.values())


def _has_efs(settings: Settings) -> bool:
    return any(c.vpc and c.vpc.efs for c in settings.container.values())


def _uses_codebuild(settings: Settings) -> bool:
    return any(c.build.backend == "codebuild" for c in settings.container.values())


def _has_scheduler(settings: Settings) -> bool:
    return bool(settings.scheduler and settings.scheduler.schedules)


def _uses_external_vpc(settings: Settings) -> bool:
    return any(c.vpc and not c.vpc.manage for c in settings.container.values())


def _uses_backup(settings: Settings) -> bool:
    """AWS Backup 系 Action が必要か。

    dsql はオンデマンドバックアップ / restore CLI が [backup] 宣言の有無に
    関わらず使えるため常に必要。rds は [backup.rds] を宣言した時だけ
    (PITR は rds:* のクラスタ属性で、AWS Backup を使わない)。
    """
    if settings.dsql is not None:
        return True
    return bool(settings.backup and settings.backup.rds)


_INBOUND_ACTIONS = [
    "ses:DescribeActiveReceiptRuleSet",
    "ses:DescribeReceiptRuleSet",
    "ses:DescribeReceiptRule",
    "ses:CreateReceiptRule",
    "ses:UpdateReceiptRule",
    "ses:DeleteReceiptRule",
    "ses:SetReceiptRulePosition",
    # 受信ドメインの stack (AWS::SES::EmailIdentity + Route53 の DKIM CNAME / MX)。
    # スタックタグが identity へ伝播するため Tag/Untag も要る
    "ses:GetEmailIdentity",
    "ses:CreateEmailIdentity",
    "ses:DeleteEmailIdentity",
    "ses:PutEmailIdentityDkimAttributes",
    "ses:PutEmailIdentityDkimSigningAttributes",
    "ses:PutEmailIdentityFeedbackAttributes",
    "ses:PutEmailIdentityMailFromAttributes",
    "ses:PutEmailIdentityConfigurationSetAttributes",
    "ses:TagResource",
    "ses:UntagResource",
    "route53:ListHostedZones",
    "route53:ChangeResourceRecordSets",
    "route53:GetChange",
]


def action_groups() -> dict[str, list[str]]:
    """feature group ごとの Action 一覧を settings 非依存で名前付きで返す。

    キーは安定した group 名 (public API。rename しない)、値はその group が
    付与する Action の list (呼び出し側が変更しても内部状態に影響しないよう
    都度コピーを返す)。出現順は `compute_actions` / `docs/permissions/aws.md`
    のテーブル順に一致する。

    `"core"` のみ常時付与群で、残りは pocket.toml の設定に応じて付与される
    feature-gated 群。`compute_actions` はこの dict を単一のソースとして
    条件に合致した group だけを連結する。
    """
    return {
        "core": list(_CORE_ACTIONS),
        "ssm": list(_SSM_ACTIONS),
        "secretsmanager": list(_SM_ACTIONS),
        "cloudfront": list(_CLOUDFRONT_ACTIONS),
        "waf": list(_WAF_ACTIONS),
        "vpc": list(_VPC_ACTIONS),
        "rds": list(_RDS_ACTIONS),
        "efs": list(_EFS_ACTIONS),
        "sqs": list(_SQS_ACTIONS),
        "sqs_alert": list(_SQS_ALERT_ACTIONS),
        "ses": list(_SES_ACTIONS),
        "inbound": list(_INBOUND_ACTIONS),
        "codebuild": list(_CODEBUILD_ACTIONS),
        "dsql": list(_DSQL_ACTIONS),
        "backup": list(_BACKUP_ACTIONS),
        "scheduler": list(_SCHEDULER_ACTIONS),
        "tag": list(_TAG_ACTIONS),
        "external_roles": list(_EXTERNAL_ROLES_ACTIONS),
    }


# [iam] external_roles で利用者が作る role の種別 (名前は {prefix}{kind}-role)
EXTERNAL_ROLE_KINDS: tuple[str, ...] = ("lambda", "scheduler", "codebuild", "backup")


def external_role_names(settings: Settings) -> dict[str, str]:
    """[iam] external_roles で利用者が事前に作る role の名前を種別ごとに返す。

    公開 API (`pocket permissions role-names` の実体)。IAM を別に管理する側が、
    pocket を deploy 時に呼ばずに自前の計算で同じ名前を作れるよう、規則は
    `{stage}-{project}-{namespace}-{kind}-role` (namespace は [iam] namespace、
    無ければ [general] namespace) に固定し、互換を保つ。構成で使わない種別
    (schedule の無い stage の scheduler 等) も常に含める (使わない role を先に
    作っておいて構わない)。

    `[container.<name>.iam] dedicated_role = true` の container は、専用の Lambda
    実行 role `{prefix}lambda-role-<name>` を key `lambda:<name>` で足す (container
    名の昇順)。
    """
    prefix = settings.external_role_prefix
    names = {kind: f"{prefix}{kind}-role" for kind in EXTERNAL_ROLE_KINDS}
    for name in sorted(settings.container):
        if settings.container[name].iam.dedicated_role:
            names[f"lambda:{name}"] = f"{prefix}lambda-role-{name}"
    return names


def _enabled_groups(settings: Settings) -> list[str]:
    """settings で付与する group の名前 (`action_groups()` の順)。"""
    rules: list[tuple[str, bool]] = [
        ("core", True),
        ("ssm", _uses_ssm(settings)),
        ("secretsmanager", _uses_sm(settings)),
        ("cloudfront", bool(settings.cloudfront)),
        ("waf", _has_waf(settings)),
        ("vpc", _has_vpc(settings)),
        ("rds", settings.rds is not None),
        ("efs", _has_efs(settings)),
        ("sqs", _has_sqs_handler(settings)),
        ("sqs_alert", _has_sqs_alert(settings) or bool(settings.inbound)),
        ("ses", settings.ses is not None),
        ("inbound", bool(settings.inbound)),
        ("codebuild", _uses_codebuild(settings)),
        ("dsql", settings.dsql is not None),
        ("backup", _uses_backup(settings)),
        ("scheduler", _has_scheduler(settings)),
        ("tag", _uses_external_vpc(settings)),
        ("external_roles", settings.iam.external_roles),
    ]
    return [name for name, condition in rules if condition]


def compute_actions(settings: Settings) -> list[str]:
    """settings から必要な AWS Action 一覧を算出する。

    順序は `docs/permissions/aws.md` のテーブル順を踏襲し、出力は決定的。
    重複は最初の出現位置を保ったまま除去する。group の中身は
    `action_groups()` を単一のソースとして参照する。
    """
    groups = action_groups()
    # external_roles: role は利用者が事前に作るため IAM の書き込みは要らない
    excluded = _IAM_ROLE_WRITE_ACTIONS if settings.iam.external_roles else frozenset()

    seen: set[str] = set()
    deduped: list[str] = []
    for name in _enabled_groups(settings):
        for action in groups[name]:
            if action in excluded:
                continue
            if action not in seen:
                seen.add(action)
                deduped.append(action)
    return deduped
