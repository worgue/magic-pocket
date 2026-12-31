from __future__ import annotations

import re
import sys
from typing import Annotated, Literal

from pydantic import BaseModel, ConfigDict, Field, computed_field, model_validator

from .django.settings import Django
from .general_settings import GeneralSettings, Vpc
from .utils import camel_logical_name, echo, get_toml_path, route_logical_name

if sys.version_info >= (3, 11):
    import tomllib
else:
    import tomli as tomllib


def _deep_merge(base: dict, override: dict) -> dict:
    """dict を再帰的に deep merge する。list やスカラーは上書き (replace)。"""
    for key, value in override.items():
        if key in base and isinstance(base[key], dict) and isinstance(value, dict):
            _deep_merge(base[key], value)
        else:
            base[key] = value
    return base


# Restrict string to a valid environment variable name
EnvStr = Annotated[str, Field(pattern="^[a-zA-Z0-9_]+$")]

# Restrict string to a valid Docker tag
TagStr = Annotated[str, Field(pattern="^[a-z0-9][a-z0-9._-]*$", max_length=128)]

# Formatted string
FormatStr = Annotated[
    str,
    Field(
        pattern="^[a-z0-9{][{}a-z0-9._-]*$",
        max_length=128,
        description=(
            "Formatted string. You can use variables: "
            "namespace, project, stage(for containers), and ref(for vpc)\n"
            "e.g) {stage}-{project}-{namespace}"
        ),
    ),
]

StoreType = Literal["sm", "ssm"]

BuildBackend = Literal["codebuild", "docker", "depot"]


_NEON_STORE_URL = "`pocket resource neon store-url --stage <stage>`"
_SELF_MANAGED_URL = (
    "接続 URL は自分で Secrets Manager / SSM に保存し、"
    '[container.<name>.secrets.user] に `{ name = "<secret 名>" }` で宣言してください。'
)


def _reject_removed_neon_keys(data):
    """[neon] の削除済みキーが残っていたら、直し方を添えて止める。

    deploy は Neon に触れない。`pocket resource neon store-url` が branch / role /
    database を用意し、接続 URL を user secret に保存する。API key は設定に持たず、
    `pocket resource neon` のコマンドだけが環境変数 NEON_API_KEY から読む。
    """
    if not isinstance(data, dict):
        return data
    if "provisioning" in data:
        if data["provisioning"] == "command":
            raise ValueError(
                "[neon] provisioning は廃止されました (deploy は neon に触れません)。"
                "この行を削除してください。"
            )
        raise ValueError(
            "[neon] provisioning は廃止されました。deploy は neon を用意しません。"
            "この行を削除し、接続 URL を [container.<name>.secrets.user] の type で"
            "宣言したうえで、API key がある場所で %s を実行してください。"
            % _NEON_STORE_URL
        )
    if "skip_check_existing" in data:
        raise ValueError(
            "[neon] skip_check_existing は廃止されました。この行を削除し、接続 URL を "
            "[container.<name>.secrets.user] の type で宣言したうえで deploy 前に "
            "%s を実行してください。" % _NEON_STORE_URL
        )
    for key in ("neon_api_key", "api_key"):
        if key in data:
            raise ValueError(
                "[neon] %s は廃止されました。API key は pocket.toml に書かず、"
                "`pocket resource neon` を実行する環境変数 NEON_API_KEY で"
                "渡してください。" % key
            )
    return data


_REMOVED_TIDB_KEYS = (
    "provisioning",
    "skip_check_existing",
    "project",
    "cluster",
    "region",
    "tidb_public_key",
    "tidb_private_key",
    "public_key",
    "private_key",
)


def _reject_removed_tidb_keys(data):
    """[tidb] の削除済みキーが残っていたら、直し方を添えて止める。

    pocket は TiDB Cloud の API を呼ばない。[tidb] は Django の DB engine を
    django_tidb にする目印で、キーを持たない。
    """
    if not isinstance(data, dict):
        return data
    for key in _REMOVED_TIDB_KEYS:
        if key in data:
            raise ValueError(
                "[tidb] %s は廃止されました (pocket は TiDB Cloud の API を"
                "呼びません)。この行を削除してください。cluster は TiDB Cloud の"
                "コンソールで用意します。%s" % (key, _SELF_MANAGED_URL)
            )
    return data


_REMOVED_USER_SECRET_TYPES = {
    "tidb_database_url": "TiDB",
    "upstash_redis_url": "Upstash",
}


# container 名の制約。リソース物理名 ({prefix}{name}-{handler} 等) の slot に
# 一様に挿入され、handler 参照のドット記法 "<container>.<handler>" の左辺にも
# なるため、英小文字 + 数字のみに制限する (hyphen を許すと物理名から container /
# handler 境界を一意に分解できない)。
_CONTAINER_NAME_RE = "^[a-z][a-z0-9]{0,31}$"


def parse_handler_ref(ref: str) -> tuple[str, str]:
    """handler 参照 "<container>.<handler>" を (container, handler) に分解する。

    cloudfront routes / scheduler の handler 指定は常にドット記法。旧形式
    (container 名なし) は移行案内付きでエラーにする。
    """
    if "." not in ref:
        raise ValueError(
            "handler 参照 '%s' には container 名が必要です。"
            ' "<container>.<handler>" のドット記法で指定してください'
            ' (例: handler = "mydjango.wsgi")。' % ref
        )
    container, handler = ref.split(".", 1)
    return container, handler


class BuildConfig(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True)

    backend: BuildBackend = "codebuild"
    compute_type: str = "BUILD_GENERAL1_MEDIUM"
    depot_project_id: str | None = None

    @model_validator(mode="before")
    @classmethod
    def accept_string(cls, data):
        if isinstance(data, str):
            return {"backend": data}
        return data


class ManagedSecretSpec(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True)

    type: Literal[
        "auto_database_url",
        "password",
        "rds_database_url",
        "rsa_pem_base64",
        "cloudfront_signing_key",
        "spa_token_secret",
        "origin_verify_secret",
        "waf_allow_secret",
        "basic_auth_credential",
    ]
    options: dict[str, str | int] = {}
    # true にすると project 共有の store ({stage}-{project}-{namespace}) に保存され、
    # 同名 + 同 spec で宣言した全 container が同じ値を共有する (strangler 移行で
    # Django の SECRET_KEY を新旧 container が共有する等)。既定の false では
    # container 単位の store ({stage}-{project}-{name}-{namespace}) に保存され、
    # container ごとに独立した値になる。複数 container での同名宣言は全宣言に
    # shared = true が必要 (偶然の同名を silent に共有させない)
    shared: bool = False
    # Used in mediator
    # PasswordOptions:
    #     length: int
    # BasicAuthCredentialOptions:
    #     username: str (必須)
    #     password: str (省略時は length/chars でランダム生成)
    # Used in runtime
    # RsaPemBase64Options:
    #     pem_base64_environ_suffix: str = "_PEM_BASE64"
    #     pub_base64_environ_suffix: str = "_PUB_BASE64"
    # CloudFrontSigningKeyOptions:
    #     pem_base64_environ_suffix: str = "_PEM_BASE64"
    #     pub_base64_environ_suffix: str = "_PUB_BASE64"
    #     id_environ_suffix: str = "_ID"

    @model_validator(mode="after")
    def check_basic_auth_options(self):
        """basic_auth_credential の options を設定読込時に fail-loud で検証する。

        username 欠落や ':' 混入は生成値 "user:pass" の形式を壊し、認証が silent に
        通らなくなるため deploy 前に落とす。
        """
        if self.type != "basic_auth_credential":
            return self
        username = self.options.get("username")
        if not isinstance(username, str) or not username:
            raise ValueError("basic_auth_credential requires options.username (str)")
        if ":" in username:
            raise ValueError("basic_auth_credential username must not contain ':'")
        password = self.options.get("password")
        if password is not None and (not isinstance(password, str) or not password):
            raise ValueError(
                "basic_auth_credential options.password must be a non-empty string"
            )
        return self


# 事前に用意した接続 URL を読む user secret の type。
# deploy は Neon の API を呼ばず、type から決まる名前の secret を読むだけ。値は
# `pocket resource neon store-url` が保存する。
UserSecretType = Literal["neon_database_url"]


class UserSecretSpec(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True)

    # name と type は排他 (name = 任意名を明示参照 / type = stored mode で正準名を導出)
    name: str | None = None  # SM: ARN or secret name, SSM: parameter name/path
    type: UserSecretType | None = None
    store: StoreType | None = None  # Noneの場合Secrets.storeを継承

    @model_validator(mode="before")
    @classmethod
    def _reject_removed_types(cls, data):
        if isinstance(data, dict):
            label = _REMOVED_USER_SECRET_TYPES.get(data.get("type"))  # type: ignore
            if label is not None:
                raise ValueError(
                    'type = "%s" は廃止されました (pocket は %s の API を'
                    "呼びません)。%s" % (data["type"], label, _SELF_MANAGED_URL)
                )
        return data

    @model_validator(mode="after")
    def check_name_or_type(self):
        # 「どちらも無し」を禁止。「両方指定」(name+type 排他) はユーザー入力時点で
        # Secrets.check_user_name_type_exclusive が弾く。ここで両方を禁止しないのは、
        # stored mode の解決後 (from_settings) に type を保持したまま導出 name を
        # 埋めた内部状態が再バリデーションを通る必要があるため。
        if self.name is None and self.type is None:
            raise ValueError(
                "UserSecretSpec requires 'name' or 'type' "
                "(name = 明示参照 / type = stored mode で正準名を自動導出)."
            )
        return self


class Secrets(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True)

    store: StoreType = "sm"
    pocket_key_format: Annotated[
        FormatStr,
        Field(
            description=(
                "Format string for pocket key. e.g) {stage}-{project}-{namespace}\n"
                "You can use variables: namespace, project, stage\n"
                "Although default value contains stage and project, "
                "it is not required. Because the secret value is stored "
                "under the stage and project key in json.\n"
                "If you remove stage or project from the key, be careful "
                "not to generate secret keys simaltaneously in different situations.\n"
                "It might cause a race condition."
            )
        ),
    ] = "{stage}-{project}-{namespace}"
    managed: Annotated[
        dict[EnvStr, ManagedSecretSpec],
        Field(
            description=(
                "These secrets are managed by magic-pocket, "
                "magic-pocket create secrets when creating lambda container."
            )
        ),
    ] = {}
    user: Annotated[
        dict[EnvStr, UserSecretSpec],
        Field(
            description=(
                "These secrets get GetSecretValue/GetParameter permissions "
                "automatically based on their store type.\n"
                "You still need to create them by yourself."
            )
        ),
    ] = {}
    extra_resources: Annotated[
        list[str],
        Field(
            description=(
                "List secret ARNs to allow GetSecretValue/GetParameter, "
                "if you want to access them from your own lambda functions.\n"
                "Supports both SM and SSM ARNs."
            )
        ),
    ] = []
    require_list_secrets: bool = False

    @model_validator(mode="after")
    def check_user_name_type_exclusive(self):
        for key, spec in self.user.items():
            if spec.name is not None and spec.type is not None:
                raise ValueError(
                    "user secret '%s': 'name' と 'type' は排他です "
                    "(name = 明示参照 / type = stored mode のどちらか一方のみ)." % key
                )
        return self

    @model_validator(mode="after")
    def check_user_type_unique(self):
        # stored mode の保存パスは type 基準 (/{pocket_key}-user/{type}) で導出する
        # ため、同一 type の user secret が複数あると保存先が衝突する。1 stage に
        # つき type は 1 個までに制限する。
        seen: dict[str, str] = {}
        for key, spec in self.user.items():
            if spec.type is None:
                continue
            if spec.type in seen:
                raise ValueError(
                    "user secret '%s' と '%s' が同一 type=%s です。stored の保存パスは "
                    "type 基準で導出されるため、1 stage につき同一 type は 1 個までに "
                    "してください。" % (key, seen[spec.type], spec.type)
                )
            seen[spec.type] = key
        return self


class ContainerIam(BaseModel):
    """Lambda 実行 role の IAM 設定。

    `[s3]` / `[dsql]` / apigateway の宣言から自動で付く権限を container ごとに外す
    (`s3` / `route53` / `dsql`) ことと、自動の権限や `secrets.extra_resources` で
    足りない権限を足す (`managed_policy_arns` / `inline_policies`) ことができる。
    """

    model_config = ConfigDict(extra="forbid", strict=True)

    s3: bool = True
    """false = `[s3]` があっても AmazonS3FullAccess を付けない。"""

    route53: bool = True
    """false = apigateway の handler があっても AmazonRoute53FullAccess を付けない。"""

    dsql: Literal["admin", "connect", "none"] = "admin"
    """`[dsql]` があるときに付ける接続の権限。

    admin = dsql:DbConnectAdmin / connect = dsql:DbConnect (runtime が作る
    POCKET_DSQL_TOKEN も admin 以外の接続用になる) / none = 付けない (権限だけを外す。
    endpoint の env と token の生成は admin と同じ)。
    """

    dedicated_role: bool = False
    """true = `[iam] external_roles` のとき、この container 専用の role
    ({external_role_prefix}lambda-role-<container 名>) を使う。

    external_roles = false では何も変わらない (元から container ごとに別の role)。
    """

    managed_policy_arns: list[str] = []
    """LambdaRole の ManagedPolicyArns に追加する AWS managed policy ARN の list。"""

    inline_policies: dict[str, dict] = {}
    """LambdaRole の Policies に追加する inline policy。

    key は PolicyName の suffix (resource_prefix が前置される)、
    value は PolicyDocument の dict (Version / Statement を含む)。
    """


class Container(BaseModel):
    """[container.<name>] — 1 つのコンテナイメージとその Lambda handler 群。

    project は複数 container を持てる (異 runtime の並行稼働 / strangler 移行)。
    managed secret は既定で container store ({stage}-{project}-{name}-{namespace})
    に保存され container ごとに独立、shared = true で project 共有の shared store
    ({stage}-{project}-{namespace}) を使う。store / pocket_key_format は全
    container で一致が必要 (Settings 側で検証)。
    """

    model_config = ConfigDict(extra="forbid", strict=True)

    vpc: Vpc | None = None
    secrets: Secrets | None = None
    handlers: dict[str, LambdaHandler] = {}
    dockerfile_path: str
    envs: dict[str, str] = {}
    # Lambda の Architectures もこの値から導出する (build と実行アーキテクチャを
    # 揃える)。未知の値は typo で x86_64 Lambda + arm64 イメージのような不一致を
    # 起こすため Literal で fail-loud にする。
    platform: Literal["linux/amd64", "linux/arm64"] = "linux/amd64"
    django: Django | None = None
    permissions_boundary: str | None = None
    iam: ContainerIam = ContainerIam()
    build: BuildConfig = BuildConfig()
    # ECR repository 名の上書き。省略時は resource_prefix + "{name}-lambda" を使う。
    # 同一 AWS アカウント内で複数 stage が同じ repo を共有したい場合に指定する
    # (build once + commit-hash 昇格で再ビルドなし deploy を成立させるため)。
    ecr_name: str | None = None

    @model_validator(mode="after")
    def check_handlers(self):
        check_command = "pocket.django.lambda_handlers.management_command_handler"
        commend_list = [h for h in self.handlers.values() if h.command == check_command]
        if 1 < len(commend_list):
            raise ValueError("Only one management command handler is allowed.")
        return self


class LambdaHandler(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True)

    command: str
    timeout: int = 30
    memory_size: int = 512
    reserved_concurrency: int | None = None
    apigateway: ApiGateway | None = None
    sqs: Sqs | None = None
    # handler 単位の env 追加/上書き ([container.<name>].envs とマージし handler 側が
    # 優先)。同一イメージを env でモード切替して複数 Lambda に並べる用途
    # (モジュールパス切替が使えない Rust 単一バイナリ等) に使う。
    envs: dict[str, str] = {}


class ApiGateway(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True)

    domain: str | None = None
    create_records: bool = True
    hosted_zone_id_override: str | None = None
    # CloudFront の lambda route に載せた handler の API は、既定で CloudFront 経由の
    # request だけを受ける (pocket が Lambda authorizer を付ける)。execute-api の URL を
    # 直接使う handler だけ true にする。lambda route に載っていない handler では
    # 何も変わらない。
    allow_direct: bool = False


_LAMBDA_SCHEDULER = "pocket.lambda_scheduler"
_DJANGO_MANAGEMENT_SCHEDULER = "pocket.django.management_lambda_scheduler"
_SQS_SCHEDULER = "pocket.sqs_scheduler"
_BUILTIN_SCHEDULERS = (_LAMBDA_SCHEDULER, _DJANGO_MANAGEMENT_SCHEDULER, _SQS_SCHEDULER)


class _ScheduleEntryBase(BaseModel):
    # 派生の LambdaScheduleEntry / DjangoManagementScheduleEntry にも継承される
    model_config = ConfigDict(extra="forbid", strict=True)

    cron: str | None = None
    rate: str | None = None
    handler: str

    @model_validator(mode="after")
    def check_cron_or_rate(self):
        if bool(self.cron) == bool(self.rate):
            raise ValueError("schedule entry must specify exactly one of cron / rate")
        return self

    @computed_field
    @property
    def schedule_expression(self) -> str:
        if self.cron:
            return f"cron({self.cron})"
        if not self.rate:
            raise RuntimeError("rate must be set (validated by check_cron_or_rate)")
        return f"rate({self.rate})"


class LambdaScheduleEntry(_ScheduleEntryBase):
    """汎用 Lambda 向け scheduler entry。任意の input dict をそのまま渡す。"""

    scheduler: Literal["pocket.lambda_scheduler"] = "pocket.lambda_scheduler"
    input: dict = {}


class DjangoManagementScheduleEntry(_ScheduleEntryBase):
    """Django management command を呼び出すショートカット scheduler entry。

    handler は management_command_handler を指す必要がある。
    Lambda には {"manage": "<shell-style command line>"} が渡され、
    handler 側で shlex.split + call_command が行われる。
    """

    scheduler: Literal["pocket.django.management_lambda_scheduler"]
    manage: str

    @model_validator(mode="after")
    def check_manage_not_empty(self):
        if not self.manage.strip():
            raise ValueError("manage must be a non-empty shell-style command")
        return self


class SqsScheduleEntry(_ScheduleEntryBase):
    """handler の SQS queue へメッセージを送る scheduler entry。

    Lambda を直接 invoke せず queue を挟むことで、リトライ/失敗系を SQS の
    visibility timeout / redrive (DLQ) に一元化する。handler は ``sqs`` を
    持つ必要がある。message は JSON 化されて MessageBody になる
    (Django の SQS management handler へは command / args / kwargs の 3 キー、
    Rust worker へはアプリの Job 型に一致する形を書く)。
    """

    scheduler: Literal["pocket.sqs_scheduler"]
    message: dict = {}


ScheduleEntry = Annotated[
    LambdaScheduleEntry | DjangoManagementScheduleEntry | SqsScheduleEntry,
    Field(discriminator="scheduler"),
]


class Scheduler(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True)

    schedules: dict[str, ScheduleEntry] = {}

    @model_validator(mode="before")
    @classmethod
    def normalize_entries(cls, data):
        """schedules entry に scheduler が省略されている場合 default を補う。

        discriminated union は discriminator が無いと validation できないため、
        scheduler フィールドが未指定なら lambda_scheduler を埋める。
        """
        if not isinstance(data, dict):
            return data
        schedules = data.get("schedules")
        if not isinstance(schedules, dict):
            return data
        for entry in schedules.values():
            if isinstance(entry, dict) and "scheduler" not in entry:
                entry["scheduler"] = _LAMBDA_SCHEDULER
        return data


class Alert(BaseModel):
    """通知宣言の共通形。

    ``Sqs.dead_letter_alert`` と ``Inbound.delivery_alert`` で使用する。
    Lambda Errors 等へ
    広げるときも「監視したいリソースに同型の ``<信号>_alert`` フィールドを生やす」
    方針でこのモデルを使い回す。``enabled = false`` は「意図した無監視」の明示
    (書き忘れと型レベルで区別するための表現)。
    """

    model_config = ConfigDict(extra="forbid", strict=True)

    enabled: bool = True
    email: str | None = None
    eventbridge: bool = False

    @model_validator(mode="after")
    def check_email_required_when_enabled(self):
        if not self.enabled:
            return self
        if self.enabled and bool(self.email) == self.eventbridge:
            raise ValueError(
                "alert requires email or eventbridge = true (どちらか一方)"
            )
        if self.email and not re.fullmatch(r"[^\s@]+@[^\s@]+\.[^\s@]+", self.email):
            raise ValueError("通知先emailの形式が不正です")
        return self


class Sqs(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True)

    batch_size: int = 10
    message_retention_period: int = 345600
    # minimum 2
    # https://docs.aws.amazon.com/AWSCloudFormation/latest/UserGuide/aws-properties-lambda-eventsourcemapping-scalingconfig.html#aws-properties-lambda-eventsourcemapping-scalingconfig-properties
    maximum_concurrency: int = 2
    # set the maxReceiveCount on the source queue's redrive policy to at least 5
    # https://docs.aws.amazon.com/lambda/latest/dg/with-sqs.html#events-sqs-queueconfig
    dead_letter_max_receive_count: int = 5
    dead_letter_message_retention_period: int = 1209600
    report_batch_item_failures: bool = True
    # DLQ 到達の通知宣言 (必須)。pocket は queue も DLQ も自動生成するため、
    # 未宣言のまま黙って無監視になるのを fail-loud で防ぐ (KN1110)
    dead_letter_alert: Alert | None = None

    @model_validator(mode="after")
    def check_dead_letter_alert_declared(self):
        if self.dead_letter_alert is None:
            raise ValueError(
                "sqs.dead_letter_alert is required so that messages falling into "
                "the dead-letter queue never go unnoticed. Either declare a "
                "notification target:\n"
                '  sqs = { dead_letter_alert = { email = "ops@example.com" } }\n'
                "or explicitly opt out of monitoring:\n"
                "  sqs = { dead_letter_alert = { enabled = false } }"
            )
        return self


class Inbound(BaseModel):
    """SES受信口。内部のSNS接続とrule順序はdeployが解決する。"""

    model_config = ConfigDict(extra="forbid", strict=True)
    domain: str
    # 受信ドメインの identity / DKIM / MX は domain ごとの stack が持つ。
    # 同じ domain を使う inbound どうしで manage_dns / hosted_zone_id_override は
    # 揃える (Settings.check_inbound_handlers が検証する)。
    # false は外部 DNS 向け: identity だけを作り、登録すべきレコードは status に出す
    manage_dns: bool = True
    hosted_zone_id_override: str | None = None
    recipients: list[str] = Field(min_length=1)
    handler: str
    rule_set: str | None = None
    enabled: bool = True
    tls_policy: Literal["Require", "Optional"] = "Require"
    scan_enabled: bool = True
    raw_prefix: str = "raw/"
    metadata_prefix: str = "metadata/"
    import_prefix: str = "imports/"
    retention_days: int = Field(ge=14)
    delivery_alert: Alert

    @model_validator(mode="after")
    def validate_inbound(self):
        if not re.fullmatch(
            r"[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?(?:\.[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?)+",
            self.domain,
        ):
            raise ValueError("inbound.domain は小文字のDNS名で指定してください")
        if len(set(self.recipients)) != len(self.recipients):
            raise ValueError("受信宛先が重複しています")
        for address in self.recipients:
            if not re.fullmatch(
                r"[a-z0-9!#$%&'+/=?^_`{|}~.-]+@" + re.escape(self.domain), address
            ):
                raise ValueError(
                    "recipients はdomain内の完全なメールアドレスを指定してください"
                )
        prefixes = [
            self.raw_prefix,
            self.metadata_prefix,
            self.import_prefix,
            "attachments/",
        ]
        for prefix in prefixes:
            if not re.fullmatch(r"[a-zA-Z0-9][a-zA-Z0-9/_-]*/", prefix):
                raise ValueError("prefixは安全な文字で指定し末尾を / にしてください")
        for index, prefix in enumerate(prefixes):
            if any(
                prefix.startswith(other) or other.startswith(prefix)
                for other in prefixes[index + 1 :]
            ):
                raise ValueError("inboundのprefixが重複しています")
        return self


class Neon(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True)

    project_name: str
    pg_version: int = 15
    # 省略時は project の default ブランチ (通常 main) を使う。stage 名との暗黙結合を
    # 避けるため。per-stage で上書きしたい場合は [<stage>.neon] に branch_name を書く
    # (stage override は from_toml の merge_stage_data で [neon] に deep-merge される)。
    # FormatStr なので {stage}/{project}/{namespace} を展開可能。動的な feature 環境で
    # 環境ごとに別ブランチを使う場合は branch_name = "{stage}" のように書く。
    branch_name: FormatStr | None = None
    # branch_name のブランチを新規作成する際の親ブランチ名。省略時は parent_id を送らず
    # Neon が project の default ブランチ (= main) から枝分かれさせる (= 現状の挙動)。
    # 非 default ブランチを親にしたい時だけ指定する (例: feature を別 stage から分岐)。
    # branch_name 同様 FormatStr。既存ブランチがあれば作成は走らないので無視される。
    parent_branch_name: FormatStr | None = None
    # deploy は Neon に触れない。`pocket resource neon store-url` が branch / role /
    # database を用意して接続 URL を保存し、deploy は保存済みの user secret を読む。
    # API key は設定に持たない (`pocket resource neon` が環境変数 NEON_API_KEY を読む)。

    @model_validator(mode="before")
    @classmethod
    def _reject_removed_keys(cls, data):
        return _reject_removed_neon_keys(data)


class TiDb(BaseModel):
    """Django の DB engine を django_tidb にする目印 (キーを持たない)。

    pocket は TiDB Cloud の API を呼ばない。接続 URL は利用者が secret に保存し、
    [container.<name>.secrets.user] に name で宣言する。
    """

    model_config = ConfigDict(extra="forbid", strict=True)

    @model_validator(mode="before")
    @classmethod
    def _reject_removed_keys(cls, data):
        return _reject_removed_tidb_keys(data)


class BackupRule(BaseModel):
    """backup plan の 1 つの rule (GFS の 1 階層)。

    rds 用 (cold storage フィールドを持たない)。Aurora の snapshot は
    AWS Backup の cold storage 非対応のため、書けないことをスキーマで保証する
    (書くと extra="forbid" で即エラー)。
    """

    model_config = ConfigDict(extra="forbid", strict=True)

    # scheduler の schedule entry と同じ表記 (cron(...) は pocket が付ける)。
    # 既定は階層ごとに定める (subclass で上書き)
    cron: str
    # recovery point を削除するまでの日数
    delete_after_days: Annotated[int, Field(ge=1)]


class DsqlBackupRule(BackupRule):
    """dsql 用の rule。cold storage (Glacier 相当) への移動を指定できる。"""

    # cold storage へ移動するまでの日数。0 で移動しない
    cold_storage_after_days: Annotated[int, Field(ge=0)] = 0

    @model_validator(mode="after")
    def check_lifecycle(self):
        # AWS Backup の制約: cold storage は最低 90 日保持されるため、
        # delete_after_days は cold_storage_after_days + 90 以上でなければ
        # ならない (違反すると API が InvalidParameterValueException を返す)
        if self.cold_storage_after_days:
            minimum = self.cold_storage_after_days + 90
            if self.delete_after_days < minimum:
                raise ValueError(
                    "delete_after_days は cold_storage_after_days + 90 以上に"
                    " してください (AWS Backup の cold storage 最低保持期間)。"
                    f" cold_storage_after_days = {self.cold_storage_after_days}"
                    f" なら {minimum} 以上が必要です。"
                )
        return self


# GFS (Grandfather-Father-Son) 階層の既定。daily は短期の細かい復元点、
# weekly / monthly は古くなるほど間隔を空けて長期保持する (歯抜けの間引き)。
# 時刻をずらしているのは同時刻の backup job 集中を避けるため。
# 長期階層 (weekly / monthly) の dsql は 90 日で cold storage へ移して
# ストレージコストを下げる (Aurora は cold storage 非対応のため warm のまま)


class DsqlDailyRule(DsqlBackupRule):
    cron: str = "0 3 * * ? *"  # 毎日 3:00
    delete_after_days: Annotated[int, Field(ge=1)] = 35
    cold_storage_after_days: Annotated[int, Field(ge=0)] = 0


class DsqlWeeklyRule(DsqlBackupRule):
    cron: str = "0 4 ? * 1 *"  # 毎週日曜 4:00
    delete_after_days: Annotated[int, Field(ge=1)] = 365
    cold_storage_after_days: Annotated[int, Field(ge=0)] = 90


class DsqlMonthlyRule(DsqlBackupRule):
    cron: str = "0 5 1 * ? *"  # 毎月 1 日 5:00
    delete_after_days: Annotated[int, Field(ge=1)] = 1095
    cold_storage_after_days: Annotated[int, Field(ge=0)] = 90


class RdsWeeklyRule(BackupRule):
    cron: str = "0 4 ? * 1 *"  # 毎週日曜 4:00
    delete_after_days: Annotated[int, Field(ge=1)] = 365


class RdsMonthlyRule(BackupRule):
    cron: str = "0 5 1 * ? *"  # 毎月 1 日 5:00
    delete_after_days: Annotated[int, Field(ge=1)] = 1095


class DsqlBackupPlan(BaseModel):
    """[backup.dsql] — dsql クラスタの GFS 定期バックアップ。

    DSQL は組み込みの自動バックアップを持たないため daily 階層から持つ
    (rds と違い PITR が無い)。宣言だけで既定の 3 階層が有効になる。
    """

    model_config = ConfigDict(extra="forbid", strict=True)

    daily: DsqlDailyRule = DsqlDailyRule()
    weekly: DsqlWeeklyRule = DsqlWeeklyRule()
    monthly: DsqlMonthlyRule = DsqlMonthlyRule()


class RdsBackupPlan(BaseModel):
    """[backup.rds] — managed rds クラスタの GFS 定期バックアップ。

    daily 階層は持たない (直近 35 日は PITR = [rds.backup].retention_days が
    秒単位で担うため。daily キーを書くと extra="forbid" で即エラー)。
    """

    model_config = ConfigDict(extra="forbid", strict=True)

    weekly: RdsWeeklyRule = RdsWeeklyRule()
    monthly: RdsMonthlyRule = RdsMonthlyRule()


class Backup(BaseModel):
    """DB 層の定期バックアップ (AWS Backup の backup plan) 設定。

    [backup.dsql] / [backup.rds] をエンジン別に宣言する (opt-in。未宣言なら
    AWS Backup は使わない)。エンジンごとに rule 構成が違う (rds は daily を
    PITR が担う / cold storage 不可) ため、plan もエンジン別に provision する。
    宣言したエンジンの資源が stage に無い場合はエラー (silent skip しない)。

    neon / tidb / upstash などの外部サービス DB は AWS Backup の対象外
    (各サービス側のバックアップ機能に依存する)。[backup.neon] などは
    スキーマに存在しないため即エラーになる。

    保存先は AWS Backup の vault (AWS 管理ストレージ)。顧客の S3 バケットを
    保存先に指定することはできないが、vault のライフサイクルが
    「warm → cold storage (Glacier 相当) → 削除」を表現するので、S3 の
    Standard → Glacier → 有効期限と同じ保持ポリシーを組める。
    """

    model_config = ConfigDict(extra="forbid", strict=True)

    # true にすると pocket からバックアップ「データ」(recovery point) を削除
    # できるようになる (`pocket backup cleanup` と destroy 時の確認プロンプト)。
    # 既定の false では pocket はデータを一切削除しない (設定 = plan の削除のみ)
    deletable: bool = False
    # cron を解釈するタイムゾーン (全 rule 共通)。AWS 既定に合わせて UTC。
    # 日本時間で回すなら timezone = "Asia/Tokyo"
    timezone: str = "UTC"
    dsql: DsqlBackupPlan | None = None
    rds: RdsBackupPlan | None = None

    @model_validator(mode="after")
    def check_has_target(self):
        if self.dsql is None and self.rds is None:
            raise ValueError(
                "[backup] には [backup.dsql] / [backup.rds] の少なくとも"
                " 一方の宣言が必要です。"
            )
        return self


class Dsql(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True)

    deletion_protection: bool = False


class RdsBackup(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True)

    # Aurora の自動バックアップ (PITR) 保持日数。AWS 既定は 1 日だが、pocket は
    # ネイティブ上限の 35 日を既定にする。1 日だと「PITR があるからいつでも
    # 戻せる」という理解と実態 (24 時間しか遡れない) が乖離するため。cluster の
    # ネイティブ属性で追加リソース・追加権限は不要、Aurora のバックアップ
    # ストレージは cluster 容量までは無課金なので、変更 (update/delete) の
    # 少ないワークロードでは保持を伸ばしても通常は増分コストが生じない。
    # 35 日を超える長期保持は [backup] (AWS Backup の backup plan) 側の責務。
    retention_days: Annotated[int, Field(ge=1, le=35)] = 35


# 自動ローテーションする (= rotation_schedule が意味を持つ) password_strategy
ROTATING_PASSWORD_STRATEGIES = frozenset({"aws-managed"})


class Rds(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True)

    managed: bool = True
    backup: RdsBackup = RdsBackup()
    vpc: Vpc | None = None  # resolve_vpc で解決
    min_capacity: float = 0.5
    max_capacity: float = 2.0
    snapshot_identifier: str | None = None
    # DB 名の上書き。未指定なら "{stage}_{project}" (他リソース名の
    # {stage}-{project} 順に合わせる)。既存クラスタ参照や snapshot 復元
    # (RestoreDBClusterFromSnapshot は DatabaseName を無視し、元の DB 名が
    # そのまま残る) で、pocket が実 DB 名を指す必要がある場合に指定する。
    database: str | None = None
    # マスターパスワードの管理方式:
    #   "aws-managed": ManageMasterUserPassword=True。RDS が生成し 7 日周期で自動
    #                  ローテーション (既定。互換)。
    #   "static":      pocket がパスワードを生成し自前 secret に保存。ローテーション
    #                  しない。RDS Proxy 無しでローテーション時ダウンタイムを避けたい
    #                  環境向け。
    password_strategy: Literal["aws-managed", "static"] = "aws-managed"  # noqa: S105 戦略名であって secret 値ではない
    # aws-managed のローテーション窓 (Secrets Manager の RotationRules)。式は UTC で
    # 解釈される (Secrets Manager にタイムゾーン指定は無い)。未指定なら pocket は
    # 窓に触れず AWS 既定 (7 日周期・UTC の 1 日全体) のまま。宣言すると deploy
    # のたびに差分を検出して RotateImmediately=False で当てる (cluster 再作成や
    # snapshot 復元で secret が作り直されても窓が既定へ戻らない)
    rotation_schedule: Annotated[str, Field(pattern=r"^(cron|rate)\(.+\)$")] | None = (
        None
    )
    # 窓の長さ ("4h" 等、1〜24 時間)。未指定なら AWS 既定 (次の窓の終わりまで)
    rotation_duration: (
        Annotated[str, Field(pattern=r"^([1-9]|1[0-9]|2[0-4])h$")] | None
    ) = None
    # managed = false (既存参照モード) 用フィールド
    secret_arn: str | None = None
    security_group_id: str | None = None

    @model_validator(mode="after")
    def check_managed_mode(self):
        unmanaged_fields = {
            "secret_arn": self.secret_arn,
            "security_group_id": self.security_group_id,
        }
        has_unmanaged = any(v is not None for v in unmanaged_fields.values())
        managed_fields = {
            "min_capacity (非デフォルト)": self.min_capacity != 0.5,
            "max_capacity (非デフォルト)": self.max_capacity != 2.0,
            "snapshot_identifier": self.snapshot_identifier is not None,
            "database": self.database is not None,
            "backup (非デフォルト)": self.backup != RdsBackup(),
            "rotation_schedule": self.rotation_schedule is not None,
            "rotation_duration": self.rotation_duration is not None,
        }
        has_managed_custom = any(managed_fields.values())

        if self.rotation_duration is not None and self.rotation_schedule is None:
            raise ValueError(
                "rotation_duration は rotation_schedule と併せて指定します。"
            )
        if (
            self.managed
            and self.rotation_schedule is not None
            and self.password_strategy not in ROTATING_PASSWORD_STRATEGIES
        ):
            raise ValueError(
                'rotation_schedule は password_strategy = "aws-managed" でのみ'
                "使用できます。static はローテーションしません。"
            )
        if self.managed and has_unmanaged:
            set_fields = [k for k, v in unmanaged_fields.items() if v is not None]
            raise ValueError(
                f"{', '.join(set_fields)} は managed = false でのみ使用できます。"
                " 既存の RDS を参照する場合は managed = false を指定してください。"
            )
        if not self.managed:
            if self.secret_arn is None:
                raise ValueError("managed = false の場合、secret_arn は必須です。")
            if self.security_group_id is None:
                raise ValueError(
                    "managed = false の場合、security_group_id は必須です。"
                )
            if self.password_strategy != "aws-managed":  # noqa: S105 戦略名であって secret 値ではない
                raise ValueError(
                    "password_strategy は managed = true でのみ使用できます。"
                    " 既存 RDS 参照時のパスワードは secret_arn の secret に従います。"
                )
            if has_managed_custom:
                set_fields = [k for k, v in managed_fields.items() if v]
                raise ValueError(
                    f"managed = false では {', '.join(set_fields)} は 使用できません。"
                )
        return self


class Ses(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True)

    from_email: str
    region: str | None = None  # None → general.region を継承
    configuration_set: str | None = None


class S3Cors(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True)

    methods: list[str]
    cloudfront: str | list[str]


class S3LifecycleRule(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True)

    id: str
    prefix: str
    expiration_days: int | None = Field(default=None, ge=1)
    noncurrent_version_expiration_days: int | None = Field(default=None, ge=1)

    @model_validator(mode="after")
    def validate_at_least_one_action(self):
        if self.expiration_days is None and (
            self.noncurrent_version_expiration_days is None
        ):
            raise ValueError(
                "expiration_days か noncurrent_version_expiration_days の"
                "少なくとも一方を指定してください。"
            )
        return self


class S3(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True)

    bucket_name_format: FormatStr = "{stage}-{project}-{namespace}"
    cors: S3Cors | None = None
    versioning: bool = False
    lifecycle_rules: list[S3LifecycleRule] = []

    def bucket_name(self, format_vars: dict[str, str]) -> str:
        """bucket_name_format を format_vars で展開したバケット名。

        S3Context と CloudFrontContext が別個に同じ導出を持っていたのを
        この 1 メソッドに集約する (Settings.format_vars を渡して使う)。
        """
        return self.bucket_name_format.format(**format_vars)


class RedirectFrom(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True)

    domain: str
    hosted_zone_id_override: str | None = None


Versioning = Literal["content_hash", "deploy_hash", "object_hash"]


class StaticSource(BaseModel):
    """`versioning = "object_hash"` の route に載せるローカルファイルの集合。

    `pocket static publish` が `dir` 配下を列挙し、`prefix` + 相対 path を論理 path
    (= map の path、`static_url(path)` の引数) にする。`hashed = false` は Vite の
    `_app/immutable` のように名前に内容 hash を持つ出力向けで、名前を変えずに置く。
    """

    model_config = ConfigDict(extra="forbid", strict=True)

    name: str
    dir: str
    prefix: str = ""
    include: list[str] = []
    exclude: list[str] = []
    hashed: bool = True

    @model_validator(mode="after")
    def check_fields(self):
        if not re.fullmatch(r"[A-Za-z0-9_-]+", self.name):
            raise ValueError(
                "sources の name は英数字と - _ だけで書いてください: %r" % self.name
            )
        if not self.dir or self.dir.startswith("/"):
            raise ValueError(
                "sources の dir は pocket.toml からの相対パスで書いてください: %r"
                % self.dir
            )
        if self.prefix.startswith("/"):
            raise ValueError(
                "sources の prefix は先頭の / を付けずに書いてください: %r"
                % self.prefix
            )
        if self.prefix and not self.prefix.endswith("/"):
            raise ValueError(
                "sources の prefix は末尾を / にしてください (例: 'img/'): %r"
                % self.prefix
            )
        return self


class RouteBuild(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True)

    dir: str
    cmd: str


class Route(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True)

    type: Literal["s3", "lambda"] = "s3"
    handler: str | None = None
    path_pattern: str = ""
    is_default: bool = False
    is_spa: bool = False
    versioning: Versioning | None = None
    spa_fallback_html: str = "index.html"
    versioned_max_age: int = 60 * 60 * 24 * 365
    ref: str = ""
    signed: bool = False
    build: RouteBuild | None = None
    upload_dir: str | None = None
    # build / upload_dir のアップロードで、今回の成果物に無い S3 key を消すか。
    # None は versioning で決める (content_hash は消さない、それ以外は消す)。
    # 解決後の値は RouteContext.delete_stale。
    delete_stale: bool | None = None
    origin_path: str | None = None
    require_token: bool = False
    login_path: str = "/api/auth/login"
    # versioning = "object_hash" の入力 (ローカルファイルの集合) と、path → 内容 hash の
    # map ファイル (git に commit する release の正本)。map 省略時は
    # pocket_static/<cloudfront 名>-<route 名>.map (RouteContext.map_path)。
    sources: list[StaticSource] = []
    map: str | None = None

    @model_validator(mode="before")
    @classmethod
    def reject_legacy_is_versioned(cls, data):
        """旧 is_versioned を明示エラーにする (#8 で versioning に統合)"""
        if isinstance(data, dict) and data.get("is_versioned"):
            raise ValueError(
                "is_versioned は廃止されました。"
                'versioning = "content_hash" を使ってください。'
            )
        return data

    @model_validator(mode="before")
    @classmethod
    def reject_legacy_build_dir(cls, data):
        """旧 build_dir / 文字列 build を明示エラーにする。

        build_dir 単独宣言は「pocket がビルドもしてくれる」誤解を招き、古い
        成果物の stale 配信 (deploy 成功ログのまま画面だけ古い) につながった。
        新スキーマでは意図を宣言で分離する:
        - pocket にビルドさせる → build = { dir, cmd } (cmd 必須)
        - ビルドは外部 (CI 等) の責任でアップロードのみ → upload_dir
        """
        if isinstance(data, dict):
            if "build_dir" in data:
                raise ValueError(
                    "build_dir は廃止されました。pocket にビルドさせる場合は"
                    ' build = { dir = "...", cmd = "..." } を、ビルド済み成果物を'
                    'アップロードするだけの場合は upload_dir = "..." を'
                    "使ってください。\n"
                    '  例) build = { dir = "frontend/dist",'
                    ' cmd = "just frontend-build" }\n'
                    '  例) upload_dir = "frontend/dist"  # ビルドは CI 等の責任'
                )
            if isinstance(data.get("build"), str):
                raise ValueError(
                    "build の文字列指定は廃止されました。ビルドコマンドと成果物"
                    "ディレクトリを組で宣言してください。\n"
                    '  例) build = { dir = "frontend/dist",'
                    ' cmd = "just frontend-build" }'
                )
        return data

    @model_validator(mode="before")
    @classmethod
    def reject_legacy_api_type(cls, data):
        """旧 type = "api" の使用を明示エラーにする(#2 での破壊的リネーム)"""
        if isinstance(data, dict) and data.get("type") == "api":
            raise ValueError(
                'type = "api" は廃止されました。type = "lambda" を使ってください。'
                " あわせて旧 api の制約が解除され、is_default = true も含めて"
                " すべての route オプションが利用可能になっています。"
            )
        return data

    @model_validator(mode="after")
    def check_origin_path(self):
        if self.type == "lambda":
            if self.origin_path is not None:
                raise ValueError("type = 'lambda' cannot use origin_path")
        elif not self.origin_path:
            # origin_path 省略 (None / "") 時は S3 の key prefix が path_pattern だけに
            # なる (origin_path も足すと media/media のように二重階層になる)。ただし
            # path_pattern が prefix を持たない catch-all (path_pattern = "" や "/*") は
            # バケット直下に散らばり他 route と衝突するため origin_path 必須のまま。
            if not self.path_pattern.rstrip("/*").lstrip("/"):
                raise ValueError(
                    "S3 route requires `origin_path` when path_pattern has no prefix "
                    "(catch-all). "
                    'Set a prefix like "/spa" to separate from other S3 routes '
                    "(e.g. Django static at /static).\n"
                    '  Example: { type = "s3", path_pattern = "", '
                    'is_default = true, origin_path = "/spa" }'
                )
        else:
            if self.origin_path == "/":
                # 「バケット直下を配信する catch-all」の意図で書かれる。汎用の
                # "must not ends with /" だと、次に origin_path 省略を試して
                # 上の catch-all エラーに当たり、メッセージ間をループするので
                # ここで意図的な非サポートだと明示する (docs: configuration.md)
                raise ValueError(
                    'origin_path = "/" (バケット直下の配信) はサポートしていません。'
                    " pocket は 1 つの S3 バケットを複数 route で共有するため、"
                    "バケット直下に向けると OAC のバケットポリシーがバケット全体の"
                    "許可になり、route を張っていない prefix のオブジェクトまで"
                    "CDN 経由で到達可能になります。\n"
                    "  prefix を与えてください。URL 上のパスは path_pattern で"
                    "決まるため、配信結果は変わりません"
                    ' (例: origin_path = "/spa")。'
                )
            if self.origin_path[0] != "/":
                raise ValueError("origin_path must starts with /")
            if self.origin_path[-1] == "/":
                raise ValueError("origin_path must not ends with /")
        return self

    def double_prefix_advisory(self) -> str | None:
        """origin_path が path_pattern の prefix と一致する場合の助言文。無ければ None。

        origin_path が path_pattern の prefix と一致すると S3 key が二重階層
        (static/static, media/media 等) になる footgun。prefix を持つ path_pattern
        では origin_path 省略で単一 prefix にできるので助言する (省略時挙動は
        check_origin_path の elif 分岐)。

        raise しない advisory なので、pydantic の mode="after" validator
        (再検証のたびに走る) ではなく Settings.from_toml から 1 回だけ
        emit する (`Settings._emit_advisories`)。二重出力を避けるため。
        """
        if self.type != "s3" or not self.origin_path:
            return None
        path_prefix = self.path_pattern.rstrip("/*").lstrip("/")
        if path_prefix and self.origin_path.strip("/") == path_prefix:
            return (
                f'S3 route origin_path = "{self.origin_path}" が '
                f'path_pattern = "{self.path_pattern}" と重複し、S3 key が '
                f"二重 prefix ({path_prefix}/{path_prefix}/...) になります。"
                " origin_path を省略すると単一 prefix "
                f"({path_prefix}/...) になり、S3 を直接操作する運用で"
                " prefix が直感的になります。"
            )
        return None

    @model_validator(mode="after")
    def check_require_token(self):
        if self.require_token and not self.is_spa:
            raise ValueError("require_token=True requires is_spa=True")
        return self

    @model_validator(mode="after")
    def check_lambda_route(self):
        if self.type == "lambda":
            if not self.handler:
                raise ValueError("handler is required when type = 'lambda'")
            if self.is_spa or self.versioning or self.signed or self.require_token:
                raise ValueError(
                    "type = 'lambda' cannot use "
                    "is_spa, versioning, signed, or require_token"
                )
            if self.build or self.upload_dir:
                raise ValueError("type = 'lambda' cannot use build or upload_dir")
        if self.handler and self.type != "lambda":
            raise ValueError("handler requires type = 'lambda'")
        return self

    @model_validator(mode="after")
    def check_build(self):
        if self.build and self.upload_dir:
            raise ValueError(
                "build と upload_dir は同時に設定できません。pocket にビルド"
                "させるなら build、外部でビルドした成果物をアップロードするだけ"
                "なら upload_dir を選んでください"
            )
        return self

    @model_validator(mode="after")
    def check_delete_stale(self):
        if self.delete_stale is not None and not (self.build or self.upload_dir):
            raise ValueError(
                "delete_stale は build か upload_dir を持つ route でだけ指定できます"
                " (アップロードしない route には消す対象がありません)"
            )
        return self

    @model_validator(mode="after")
    def check_flags(self):
        if self.is_spa and self.versioning:
            raise ValueError("is_spa と versioning は同時に設定できません")
        return self

    @model_validator(mode="after")
    def check_object_hash(self):
        """object_hash は sources から `pocket static publish` で上げる route。

        deploy が触る build / upload_dir と排他にし (publish の経路を 1 つにする)、
        署名 URL は第 1 段では扱わない。
        """
        if self.versioning == "object_hash":
            if not self.sources:
                raise ValueError(
                    'versioning = "object_hash" には sources を 1 つ以上宣言して'
                    'ください (例: sources = [{ name = "data", dir = "data" }])'
                )
            if self.build or self.upload_dir:
                raise ValueError(
                    'versioning = "object_hash" と build / upload_dir は同時に'
                    "設定できません (object_hash は pocket static publish で"
                    "上げます)"
                )
            if self.signed:
                raise ValueError(
                    'versioning = "object_hash" と signed は同時に設定できません'
                )
            names = [s.name for s in self.sources]
            dupes = sorted({n for n in names if names.count(n) > 1})
            if dupes:
                raise ValueError(
                    "sources の name が重複しています: %s" % ", ".join(dupes)
                )
        else:
            if self.sources:
                raise ValueError(
                    'sources は versioning = "object_hash" の route でだけ使えます'
                )
            if self.map is not None:
                raise ValueError(
                    'map は versioning = "object_hash" の route でだけ使えます'
                )
        return self

    @model_validator(mode="after")
    def check_is_default(self):
        if self.is_default and self.path_pattern:
            raise ValueError("is_default route must have empty path_pattern")
        if not self.is_default and not self.path_pattern:
            raise ValueError(
                "route with empty path_pattern must have is_default = true"
            )
        return self

    @model_validator(mode="after")
    def check_path_pattern(self):
        if self.path_pattern:
            if self.path_pattern[0] != "/":
                raise ValueError("non default path_pattern must starts with /")
            if self.path_pattern[-1] == "/":
                raise ValueError("path_pattern must not ends with /")
            if self.path_pattern.startswith("/.pocket"):
                # bucket 直下の .pocket/ は object_hash の release 表の置き場
                # (CloudFront から到達しないことが前提)。route で露出させない
                raise ValueError(
                    "path_pattern に /.pocket で始まる値は使えません"
                    " (pocket の内部 metadata の置き場です)"
                )
        return self

    @model_validator(mode="after")
    def check_ref(self):
        if self.ref:
            if self.path_pattern[-2:] != "/*":
                raise ValueError("When ref is set, path_pattern must end with /*")
        return self


# WAF の path 一致 (allow_rules / rate_limits の path) に許す文字。RFC 3986 の
# pchar + "/" から、CFn template の YAML 文字列に素で埋め込めない '"' と '\\' を
# 除いたもの。末尾の '*' (prefix 一致) は別に扱う
_WAF_PATH_SAFE_CHARS = frozenset(
    "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789/-._~!$&'()+,;=:@%"
)


# ByteMatchStatement.SearchString の上限 (AWS WAFv2 の制約、bytes)
WAF_PATH_MAX_BYTES = 200


def validate_waf_path(path: str, field: str) -> str:
    """WAF の path 宣言を検証する。

    '/' 始まり、'*' は末尾のみ、安全な文字だけ、'*' を除いた本体が 200 bytes 以内
    (ByteMatchStatement.SearchString の上限。超えると deploy 時に CloudFormation が
    失敗するので手前で止める)。
    """
    if not path.startswith("/"):
        raise ValueError("%s: path は '/' で始めてください: %s" % (field, path))
    if "*" in path[:-1]:
        raise ValueError(
            "%s: path の '*' は末尾 (prefix 一致) のみ使用できます: %s" % (field, path)
        )
    body = path[:-1] if path.endswith("*") else path
    bad = sorted({c for c in body if c not in _WAF_PATH_SAFE_CHARS})
    if bad:
        raise ValueError(
            "%s: path に使えない文字が含まれています %s: %s"
            % (field, "".join(bad), path)
        )
    if len(body.encode()) > WAF_PATH_MAX_BYTES:
        raise ValueError(
            "%s: path は ('*' を除いて) %d bytes 以内にしてください (%d bytes): %s"
            % (field, WAF_PATH_MAX_BYTES, len(body.encode()), path)
        )
    return path


# origin verify 用 managed secret の予約キー。Lambda runtime env 名にも
# なる (string secret はキー名がそのまま env 名)。pocket.django.origin_verify の
# ORIGIN_VERIFY_SECRET_ENV と一致させること。
ORIGIN_VERIFY_SECRET_KEY = "POCKET_ORIGIN_VERIFY_SECRET"  # noqa: S105 secret 値ではなくキー/env 名


class CloudFrontWafAllowRule(BaseModel):
    """WAF の他ルールより先に評価される allow ルールの宣言。

    IP allowlist で閉じた stage でも、外形 smoke や uptime チェックの経路を
    宣言的に開けるための口。`path` / `header` の少なくとも一方が必要:

    - `path` のみ: その path を誰でも素通し (公開しても実害が無いもの向け)
    - `header` のみ: managed secret のキー名。pocket が secret を自動生成し、
      固定ヘッダ `x-pocket-waf-allow` に同値を載せた呼び手だけを通す
    - 両方: path と header の AND (その path かつ secret 持ちのみ)

    どちらも「WAF を弱める」宣言なので、deploy 時に一覧が表示される。
    """

    model_config = ConfigDict(extra="forbid", strict=True)

    path: str | None = None
    header: EnvStr | None = None

    @model_validator(mode="after")
    def check_rule(self):
        if self.path is None and self.header is None:
            raise ValueError(
                "allow_rules: path か header の少なくとも一方を指定してください。"
            )
        if self.path is not None:
            validate_waf_path(self.path, "allow_rules")
        # 同じキーにすると、呼び手に配るトークンが origin verify の secret と
        # 同じ値になり、CloudFront を通さない直接の request が検証を通ってしまう
        if self.header == ORIGIN_VERIFY_SECRET_KEY:
            raise ValueError(
                f"allow_rules: header に '{ORIGIN_VERIFY_SECRET_KEY}' は使えません "
                f"(origin verify の secret のキー名です)。別のキー名を使ってください。"
            )
        return self


# AWS WAF の rate-based rule が受け付ける集計窓 (秒)
WAF_RATE_LIMIT_WINDOWS = (60, 120, 300, 600)
# AWS WAF の quota: WebACL あたりの rate-based rule 数
WAF_RATE_LIMIT_MAX_RULES = 10


class CloudFrontWafRateLimit(BaseModel):
    """WAF の rate-based rule (送信元 IP ごとのレートリミット) の宣言。

    `window_sec` 秒あたり `limit` 回を超えた送信元 IP に、超過している間
    `action` を適用する。**他のどのルールよりも先に評価される**ので、
    allow_rules の秘密ヘッダを持つ呼び手や IP allowlist 済みの IP も対象になる
    (漏れた秘密ヘッダや侵害された内部経路からの大量引き抜きの速度に上限を
    付けるため)。

    - `block`: 429 を返す (allowlist 外の 403 と区別できるように)
    - `count`: 止めずに CloudWatch メトリクスに記録するだけ (閾値の観測用)
    - `path`: allow_rules と同じ prefix 一致。省略で全リクエストを数える

    集計キーは送信元 IP 固定。CloudFront 配下では WAF が見る IP が viewer の
    IP なので、X-Forwarded-For の設定は不要。
    """

    model_config = ConfigDict(extra="forbid", strict=True)

    limit: int = Field(ge=10, le=2_000_000_000)
    window_sec: int = 300
    action: Literal["block", "count"] = "block"
    path: str | None = None

    @model_validator(mode="after")
    def check_rule(self):
        if self.window_sec not in WAF_RATE_LIMIT_WINDOWS:
            raise ValueError(
                "rate_limits: window_sec は %s のいずれかにしてください: %d"
                % (" / ".join(str(w) for w in WAF_RATE_LIMIT_WINDOWS), self.window_sec)
            )
        if self.path is not None:
            validate_waf_path(self.path, "rate_limits")
        return self


class CloudFrontWaf(BaseModel):
    """CloudFront に attach する WAFv2 WebACL の宣言。

    block を書くだけで us-east-1 に WebACL が作成され、CloudFront distribution
    に attach される。デフォルトは `enable_ip_set = true`、つまり IP allowlist
    モード (許可済み IP 以外は全 block)。`enable_ip_set = false` に倒すと
    IPSet 自体を作らず、managed_rule_groups のみで「許可ベース + 怪しい
    リクエストだけ block」する構成になる。

    `IPSet` の中身 (実際の CIDR 一覧) は `pocket waf ip ...` CLI で投入する
    (toml には IP リテラルを書けない設計; 真実源を CLI 一本に絞ることで
    drift 事故を防ぐ)。`allow_rules` の secret も同じ思想で toml に値を
    書かせず、pocket の managed secret 経路で自動生成・管理する。
    """

    model_config = ConfigDict(extra="forbid", strict=True)

    enable_ip_set: bool = True
    managed_rule_groups: list[str] = []
    # IPSet / managed rules より先に評価される allow (match しなければ従来どおり)
    allow_rules: list[CloudFrontWafAllowRule] = []
    # 全ルールの先頭で評価される rate-based rule (宣言順 = 評価順)
    rate_limits: list[CloudFrontWafRateLimit] = []

    @model_validator(mode="after")
    def _must_have_some_rule(self):
        if len(self.rate_limits) > WAF_RATE_LIMIT_MAX_RULES:
            raise ValueError(
                "[cloudfront.<name>.waf]: rate_limits は %d 件までです"
                " (AWS WAF の WebACL あたりの rate-based rule 数の上限): %d 件"
                % (WAF_RATE_LIMIT_MAX_RULES, len(self.rate_limits))
            )
        blocking_rate_limits = [r for r in self.rate_limits if r.action == "block"]
        if (
            not self.enable_ip_set
            and not self.managed_rule_groups
            and not blocking_rate_limits
        ):
            raise ValueError(
                "[cloudfront.<name>.waf]: enable_ip_set = false の場合は"
                ' managed_rule_groups か action = "block" の rate_limits を'
                " 1 つ以上指定してください。どれも無いと WebACL が何も遮断しない"
                " pass-through 状態になり、WAF を attach する意味がありません"
                ' (action = "count" の rate_limits は観測だけで遮断しません)。'
            )
        return self


class CloudFront(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True)

    domain: str | None = None
    hosted_zone_id_override: str | None = None
    redirect_from: list[RedirectFrom] = []
    routes: list[Route] = []
    signing_key: str | None = None
    token_secret: str | None = None
    # distribution 全体 (lambda route 含む全 behavior) に Basic 認証を掛ける。
    # 値は managed secret (type="basic_auth_credential") のキー名。公開前の
    # sandbox/stg サイトを雑に隠す用途。Authorization ヘッダを占有するため、
    # アプリ自身が Authorization ヘッダ認証 (Bearer 等) を使う API とは併用不可
    # (cookie/session 認証は問題ない)。
    basic_auth: str | None = None
    managed_assets: str | None = None
    waf: CloudFrontWaf | None = None
    # 廃止予定 (書かなくてよい)。true / false のどちらでも挙動は変わらない。
    # lambda route を持つ cloudfront は、常に origin へ secret header
    # (managed secret `POCKET_ORIGIN_VERIFY_SECRET`) を付け、handler の API は
    # Lambda authorizer でその header を検証する (直接の経路を開けるのは handler の
    # `apigateway = { allow_direct = true }`)。
    enable_origin_verify: bool = False
    # origin へ付ける secret header の値を、この cloudfront と lambda route の
    # container だけのものにする (既定は project × stage で 1 つの値)。値は同じ key 名の
    # まま container store に置く。lambda route が指す container は 1 つだけで、その
    # container が他の cloudfront の lambda route に載っていないことが要る。
    dedicated_origin_verify_secret: bool = False

    @model_validator(mode="after")
    def check_domain_redirect_from(self):
        if self.domain is None and self.redirect_from:
            raise ValueError("redirect_from requires domain to be set")
        return self

    @model_validator(mode="after")
    def check_logical_id_uniqueness(self):
        """導出される CFn 論理 ID / Origin Id の衝突・空文字を検証する。

        非英数字は除去されるため `/foo-bar/*` と `/foobar/*` は同名になり、
        テンプレートの論理 ID 重複で deploy が失敗する (prefix 重複検査は
        すり抜ける)。redirect_from の domain も同様。
        """
        seen_routes: dict[str, str] = {}
        for route in self.routes:
            name = route_logical_name(route.path_pattern)
            if not name.strip("-"):
                raise ValueError(
                    "path_pattern '%s' から CloudFormation 論理 ID を導出でき"
                    'ません。catch-all は path_pattern = "" (is_default = true) '
                    "を使ってください。" % route.path_pattern
                )
            if name in seen_routes:
                raise ValueError(
                    "routes '%s' と '%s' は同じ CloudFormation 論理 ID '%s' を"
                    "導出します (英数字以外は除去されます)。"
                    "区別可能な path prefix を使ってください。"
                    % (seen_routes[name], route.path_pattern, name)
                )
            seen_routes[name] = route.path_pattern
        seen_domains: dict[str, str] = {}
        for rf in self.redirect_from:
            key = camel_logical_name(rf.domain)
            if key in seen_domains:
                raise ValueError(
                    "redirect_from '%s' と '%s' は同じ CloudFormation 論理 ID "
                    "'%s' を導出します。" % (seen_domains[key], rf.domain, key)
                )
            seen_domains[key] = rf.domain
        return self

    @model_validator(mode="after")
    def check_token_secret(self):
        has_require_token = any(r.require_token for r in self.routes)
        if has_require_token and not self.token_secret:
            raise ValueError(
                "token_secret is required when route has require_token=true"
            )
        return self

    @model_validator(mode="after")
    def check_routes(self):
        if len(self.routes) == 0:
            raise ValueError("routes must have at least one route")
        defaults = [r for r in self.routes if r.is_default]
        if len(defaults) != 1:
            raise ValueError("routes must have exactly one is_default = true route")
        return self

    @model_validator(mode="after")
    def check_route_ref_unique(self):
        refs = [r.ref for r in self.routes if r.ref]
        seen: set[str] = set()
        for ref in refs:
            if ref in seen:
                raise ValueError(
                    f"routes の ref '{ref}' が重複しています。"
                    "ref は route を一意に識別するため、同じ値を複数の route に"
                    "設定することはできません。"
                )
            seen.add(ref)
        return self

    @model_validator(mode="after")
    def check_route_s3_prefix_overlap(self):
        """S3 ルート同士の S3 prefix が重複していないことを検証する。

        一方の prefix がもう一方の prefix の親になっている場合、
        s3 sync --delete 等で意図せずファイルが削除される危険がある。
        """
        # origin_path 省略 (None / "") の S3 route も、path_pattern 由来の prefix で
        # 衝突検査に含める (含めないと空 origin route が別 route と衝突しても
        # 検出できない)。
        s3_routes = [r for r in self.routes if r.type == "s3"]
        prefixes: list[tuple[str, str]] = []
        for route in s3_routes:
            label = route.ref or route.path_pattern or "default"
            origin_path = route.origin_path or ""
            prefix = (origin_path + route.path_pattern.rstrip("/*")).lstrip("/")
            prefixes.append((label, prefix))

        for i, (label_a, prefix_a) in enumerate(prefixes):
            for label_b, prefix_b in prefixes[i + 1 :]:
                if prefix_a == prefix_b:
                    raise ValueError(
                        "ルート '%s' と '%s' の S3 prefix が同一です: '%s'"
                        % (label_a, label_b, prefix_a)
                    )
                if prefix_b.startswith(prefix_a + "/"):
                    raise ValueError(
                        "ルート '%s' の S3 prefix '%s' は"
                        "ルート '%s' の S3 prefix '%s' "
                        "の子パスです。"
                        "s3 sync --delete 等で意図せず"
                        "ファイルが削除される危険があります。"
                        % (label_b, prefix_b, label_a, prefix_a)
                    )
                if prefix_a.startswith(prefix_b + "/"):
                    raise ValueError(
                        "ルート '%s' の S3 prefix '%s' は"
                        "ルート '%s' の S3 prefix '%s' "
                        "の子パスです。"
                        "s3 sync --delete 等で意図せず"
                        "ファイルが削除される危険があります。"
                        % (label_a, prefix_a, label_b, prefix_b)
                    )
        return self


class Iam(BaseModel):
    """[iam] — pocket が作る IAM role の扱い (project 共通。stage 上書き可)。"""

    model_config = ConfigDict(extra="forbid", strict=True)

    external_roles: bool = False
    """true なら pocket は IAM role を作らず、既存の role を名前で参照する。

    role は種別ごとに 1 つ (Lambda 実行 / scheduler / CodeBuild / AWS Backup) で、
    名前は `{stage}-{project}-{namespace}-{kind}-role`。`pocket permissions
    role-names` が返す。

    role (Lambda 実行 / scheduler / CodeBuild / AWS Backup) は利用者が事前に作る。
    必要な role 名と policy は `pocket permissions roles` が出力する。deploy は
    role が存在し pocket の service を信頼しているかだけを変更前に検査し、
    policy の中身は見ない (充足は role の持ち主の責任)。
    deploy 権限から IAM の書き込み (CreateRole / PutRolePolicy 等) を外せる。
    """

    namespace: str | None = None
    """external_roles の role 名に使う namespace。既定は [general] namespace。

    role 名だけに効く (SQS / store / S3 など他のリソース名は変えない)。role を
    組織の IAM 管理で作る場合に、pocket.toml を読まずに名前を決められるよう
    組織側の固定値 (例: "platform") を置く。pocket 自身が作る同種の role
    ({prefix}codebuild-role / {prefix}backup-role) との名前の衝突も避けられる。
    """


RDS_WITHOUT_VPC_CONTAINER_ADVISORY = (
    "[rds] を使える VPC 内の container がありません。撤去の途中なら "
    "`pocket resource rds destroy` → `pocket resource vpc destroy` の後に "
    "[rds] / [vpc] の宣言を外してください。この状態の deploy は RDS を新しく作りません"
)


class Settings(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True)

    general: GeneralSettings
    stage: TagStr
    vpc: Vpc | None = None
    container: dict[str, Container] = {}
    neon: Neon | None = None
    tidb: TiDb | None = None
    dsql: Dsql | None = None
    rds: Rds | None = None
    # DB 層の定期バックアップ (opt-in。宣言時のみ AWS Backup を provision する)
    backup: Backup | None = None
    ses: Ses | None = None
    inbound: dict[str, Inbound] = {}
    s3: S3 | None = None
    cloudfront: dict[str, CloudFront] = {}
    scheduler: Scheduler | None = None
    iam: Iam = Iam()

    @property
    def project_name(self):
        return self.general.project_name

    @property
    def region(self):
        return self.general.region

    @property
    def namespace(self):
        return self.general.namespace

    @property
    def prefix_template(self):
        return self.general.prefix_template

    @property
    def format_vars(self) -> dict[str, str]:
        """FormatStr 展開用の変数一式。

        context.py の各 from_settings が個別に組み立てていた同一 dict を
        一元化したもの。導出規則は Rust 側 (config.rs の format_vars) と
        揃える必要があるため変えないこと (ズレると secret / queue 名が silent に
        食い違う)。
        """
        return {
            "namespace": self.namespace,
            "stage": self.stage,
            "project": self.project_name,
        }

    @property
    def resource_prefix(self) -> str:
        """リソース名の共通 prefix。e.g) dev-myprj-pocket-

        prefix_template を format_vars で展開したもの。context.py の
        Container / Dsql / Rds / CloudFront が同一計算を重複させていた。
        """
        return self.prefix_template.format(**self.format_vars)

    @property
    def external_role_prefix(self) -> str:
        """[iam] external_roles の role 名の prefix。e.g) dev-myprj-platform-

        resource_prefix と同じ形で、namespace だけ [iam] namespace で上書きできる。
        """
        return self.prefix_template.format(
            **{**self.format_vars, "namespace": self.iam.namespace or self.namespace}
        )

    @model_validator(mode="before")
    @classmethod
    def reject_legacy_awscontainer(cls, data):
        """旧 [awscontainer] (単数) を明示エラーにする (0.29.0 の破壊的リネーム)。"""
        if isinstance(data, dict) and "awscontainer" in data:
            raise ValueError(
                "[awscontainer] は廃止されました。[container.<name>] の dict 形式に"
                "移行してください (container は複数宣言できます)。\n"
                "  例) [awscontainer] → [container.mydjango]\n"
                "      [awscontainer.handlers.wsgi] → "
                "[container.mydjango.handlers.wsgi]\n"
                "      [sandbox.awscontainer] → [sandbox.container.mydjango]\n"
                "  あわせて cloudfront routes / scheduler の handler 参照を "
                '"<container>.<handler>" のドット記法に変更してください '
                '(例: handler = "mydjango.wsgi")。移行手順は CHANGELOG 0.29.0 を'
                "参照。"
            )
        return data

    @model_validator(mode="before")
    @classmethod
    def reject_removed_upstash(cls, data):
        """廃止した [upstash] を明示エラーにする。"""
        if isinstance(data, dict) and "upstash" in data:
            raise ValueError(
                "[upstash] は廃止されました (pocket は Upstash の API を呼びません)。"
                "この節を削除してください。database は Upstash のコンソールで"
                "用意します。" + _SELF_MANAGED_URL
            )
        return data

    @model_validator(mode="after")
    def check_container_names(self):
        for name in self.container:
            if not re.match(_CONTAINER_NAME_RE, name):
                raise ValueError(
                    "container 名 '%s' が不正です。英小文字始まりの英小文字+数字"
                    " (最大 32 文字、hyphen 不可) にしてください。物理リソース名の"
                    " slot とドット記法の一意分解に使うための制約です。" % name
                )
        return self

    @model_validator(mode="after")
    def check_container_secrets_consistency(self):
        """container 間の secrets 宣言の整合性を検証する。

        - store / pocket_key_format は全 container で一致 (shared store は project
          共有で、container store もこの設定から導出するため)
        - managed secret の同名宣言: 無印同士は container store が別れて独立した
          値になるため自由 (spec 相違も可)。shared = true 同士は同一値を共有する
          ため spec 一致が必要。shared と無印の混在も許可する (shared 宣言側だけ
          が値を共有し、無印側は独立。「2 container で共有 + 1 container は独立」
          のようなユースケースがある)
        - user secret の同名宣言は spec 一致のみ要求する (stored mode の保存先は
          常に project 共有の参照で、生成を伴わないため)
        """
        stores: dict[str, str] = {}
        formats: dict[str, str] = {}
        shared_owners: dict[str, tuple[str, ManagedSecretSpec]] = {}
        user_owners: dict[str, tuple[str, UserSecretSpec]] = {}
        for name, c in self.container.items():
            if not c.secrets:
                continue
            stores[name] = c.secrets.store
            formats[name] = c.secrets.pocket_key_format
            for key, spec in c.secrets.managed.items():
                if not spec.shared:
                    continue
                if key in shared_owners and shared_owners[key][1] != spec:
                    raise ValueError(
                        "shared managed secret '%s' が container '%s' と '%s' で"
                        "異なる spec で宣言されています。共有する secret は"
                        "全宣言で同一 spec にしてください。"
                        % (key, shared_owners[key][0], name)
                    )
                shared_owners.setdefault(key, (name, spec))
            for key, spec in c.secrets.user.items():
                if key in user_owners and user_owners[key][1] != spec:
                    raise ValueError(
                        "user secret '%s' が container '%s' と '%s' で異なる"
                        " spec で宣言されています。同名 key は同一 spec にするか、"
                        "別の key 名を使ってください。"
                        % (key, user_owners[key][0], name)
                    )
                user_owners.setdefault(key, (name, spec))
        if len(set(stores.values())) > 1:
            raise ValueError(
                "secrets.store は全 container で一致が必要です: %s"
                % ", ".join("%s=%s" % kv for kv in sorted(stores.items()))
            )
        if len(set(formats.values())) > 1:
            raise ValueError(
                "secrets.pocket_key_format は全 container で一致が必要です: %s"
                % ", ".join("%s=%s" % kv for kv in sorted(formats.items()))
            )
        return self

    def project_secrets_base(self) -> Secrets:
        """project 共有の secrets store 設定 (store / pocket_key_format) を返す。

        managed / user は含まない (store 設定のみ)。secrets を宣言する container が
        無ければ既定値。一致は check_container_secrets_consistency で検証済みなので
        最初に見つかった宣言を使ってよい。
        """
        for c in self.container.values():
            if c.secrets:
                return Secrets(
                    store=c.secrets.store,
                    pocket_key_format=c.secrets.pocket_key_format,
                )
        return Secrets()

    def container_format_vars(self, name: str) -> dict[str, str]:
        """container store の pocket_key 導出用 format 変数。

        namespace slot に container 名を前置することで、既定 format では
        `{stage}-{project}-{name}-{namespace}` になる。pocket_key_format を
        独自化していても container slot が保たれる。
        """
        format_vars = self.format_vars
        format_vars["namespace"] = f"{name}-{format_vars['namespace']}"
        return format_vars

    def dedicated_origin_verify_containers(self) -> set[str]:
        """専用の origin verify の secret を使う container の名前。

        cloudfront の `dedicated_origin_verify_secret` から導く。cloudfront と
        container が 1:1 であることは _check_cloudfront_dedicated_origin_verify で
        検証済み。
        """
        return {
            container
            for cf in self.cloudfront.values()
            if cf.dedicated_origin_verify_secret
            for container in self._lambda_route_containers(cf)
        }

    def _lambda_route_containers(self, cf: CloudFront) -> set[str]:
        """cloudfront の lambda route が指す container の名前。"""
        return {
            parse_handler_ref(route.handler)[0]
            for route in cf.routes
            if route.type == "lambda" and route.handler
        }

    def managed_secret_owners(self, key: str) -> list[tuple[str, ManagedSecretSpec]]:
        """key を宣言している (container 名, spec) の一覧 (container 名順)。"""
        owners: list[tuple[str, ManagedSecretSpec]] = []
        for name in sorted(self.container):
            secrets = self.container[name].secrets
            if secrets and key in secrets.managed:
                owners.append((name, secrets.managed[key]))
        return owners

    def find_managed_secret(self, key: str) -> ManagedSecretSpec | None:
        """全 container の secrets.managed から key の spec を探す。"""
        owners = self.managed_secret_owners(key)
        return owners[0][1] if owners else None

    @model_validator(mode="after")
    def check_inbound_handlers(self):
        handlers: set[str] = set()
        recipients: set[str] = set()
        dns: dict[str, tuple[bool, str | None]] = {}
        for name, inlet in self.inbound.items():
            if not inlet.manage_dns and inlet.hosted_zone_id_override:
                raise ValueError(
                    "manage_dns = false では hosted_zone_id_override を指定できません"
                )
            declared = (inlet.manage_dns, inlet.hosted_zone_id_override)
            if dns.setdefault(inlet.domain, declared) != declared:
                raise ValueError(
                    "同じdomainのinboundは manage_dns と hosted_zone_id_override を"
                    "揃えてください"
                )
            if not re.fullmatch(_CONTAINER_NAME_RE, name):
                raise ValueError("inbound名はcontainer名と同じ形式で指定してください")
            container, _, handler = self.resolve_handler(inlet.handler)
            if handler.sqs is None or not handler.sqs.report_batch_item_failures:
                raise ValueError(
                    "inbound.handlerにはpartial batch response対応SQS workerが必要です"
                )
            if inlet.handler in handlers or recipients.intersection(inlet.recipients):
                raise ValueError("inboundのhandlerまたは宛先が重複しています")
            if "POCKET_INBOUND" in self.container[container].envs or any(
                "POCKET_INBOUND" in item.envs
                for item in self.container[container].handlers.values()
            ):
                raise ValueError("POCKET_INBOUND はpocketが管理します")
            handlers.add(inlet.handler)
            recipients.update(inlet.recipients)
        return self

    def resolve_handler(self, ref: str) -> tuple[str, str, LambdaHandler]:
        """ドット記法の handler 参照を解決する。

        戻り値は (container 名, handler key, LambdaHandler)。存在しない参照は
        ValueError (呼び出し側 validator がメッセージに文脈を足す)。
        """
        container_name, handler_key = parse_handler_ref(ref)
        if container_name not in self.container:
            raise ValueError(
                "handler '%s': container '%s' が [container.<name>] に"
                "ありません。" % (ref, container_name)
            )
        handlers = self.container[container_name].handlers
        if handler_key not in handlers:
            raise ValueError(
                "handler '%s': container '%s' に handler '%s' がありません。"
                % (ref, container_name, handler_key)
            )
        return container_name, handler_key, handlers[handler_key]

    @computed_field
    @property
    def slug(self) -> str:
        """Identify the environment. e.g) dev-myprj"""
        return "%s-%s" % (self.stage, self.general.project_name)

    def _check_cloudfront_token_secret(self, name: str, cf: CloudFront):
        if not cf.token_secret:
            return
        if not self.container:
            raise ValueError(
                f"cloudfront.{name}: container is required when token_secret is set"
            )
        if self.find_managed_secret(cf.token_secret) is None:
            raise ValueError(
                f"cloudfront.{name}: token_secret '{cf.token_secret}' "
                f"not found in container secrets.managed"
            )

    def _check_cloudfront_basic_auth(self, name: str, cf: CloudFront):
        if not cf.basic_auth:
            return
        spec = self.find_managed_secret(cf.basic_auth)
        if spec is None:
            raise ValueError(
                f"cloudfront.{name}: basic_auth '{cf.basic_auth}' "
                f"not found in container secrets.managed"
            )
        # 値は "user:pass" 形式である必要がある。他 type (password 等) を参照すると
        # 形式不一致で認証が silent に壊れるため type を固定する
        if spec.type != "basic_auth_credential":
            raise ValueError(
                f"cloudfront.{name}: basic_auth '{cf.basic_auth}' must be "
                f"type='basic_auth_credential' (got '{spec.type}')"
            )

    def _check_cloudfront_entry(self, name: str, cf: CloudFront):
        for route in cf.routes:
            if route.signed and not cf.signing_key:
                raise ValueError(
                    f"cloudfront.{name}: signing_key is required "
                    f"when route has signed=true"
                )
            if route.type == "lambda":
                if not route.handler:
                    raise ValueError(
                        f"cloudfront.{name}: handler is required "
                        f"when route has type='lambda'"
                    )
                if not self.container:
                    raise ValueError(
                        f"cloudfront.{name}: container is required "
                        f"when route has type='lambda'"
                    )
                try:
                    _, _, handler = self.resolve_handler(route.handler)
                except ValueError as e:
                    raise ValueError(f"cloudfront.{name}: {e}") from e
                if not handler.apigateway:
                    raise ValueError(
                        f"cloudfront.{name}: handler '{route.handler}' "
                        f"must have apigateway configured for lambda route"
                    )
        self._check_cloudfront_token_secret(name, cf)
        self._check_cloudfront_basic_auth(name, cf)
        self._check_cloudfront_secret_ref_uniqueness(name, cf)
        self._check_cloudfront_origin_verify(name, cf)
        self._check_cloudfront_dedicated_origin_verify(name, cf)
        self._check_cloudfront_waf_allow_rules(name, cf)

    def _check_cloudfront_secret_ref_uniqueness(self, name: str, cf: CloudFront):
        """cloudfront が名前参照する managed secret の一意性を検証する。

        token_secret / basic_auth / signing_key は key 名でしか参照できないため、
        値の候補が 1 つに決まる必要がある。候補は「shared 宣言 (全体で 1 値)」と
        「無印宣言 (container ごとに 1 値)」の合計で数える。参照されない同名宣言
        は独立した別の値として問題ない。
        """
        for label, key in (
            ("token_secret", cf.token_secret),
            ("basic_auth", cf.basic_auth),
            ("signing_key", cf.signing_key),
        ):
            if not key:
                continue
            owners = self.managed_secret_owners(key)
            unshared = [n for n, spec in owners if not spec.shared]
            has_shared = any(spec.shared for _n, spec in owners)
            value_sources = len(unshared) + (1 if has_shared else 0)
            if value_sources > 1:
                shared_note = "あり" if has_shared else "なし"
                raise ValueError(
                    f"cloudfront.{name}: {label} '{key}' の値の候補が複数あり"
                    f"どれを使うか曖昧です (shared 宣言: {shared_note} / "
                    f"無印宣言: {', '.join(unshared)})。参照される secret は"
                    f"全宣言に shared = true を付けて値を 1 つにするか、一意の"
                    f" key 名にしてください。"
                )

    def _check_cloudfront_waf_allow_rules(self, name: str, cf: CloudFront):
        if not cf.waf:
            return
        headers = {r.header for r in cf.waf.allow_rules if r.header}
        if not headers:
            return
        # header 付き allow rule の secret は managed secret 経路 (pocket_store)
        # で生成・保存されるため container が前提になる
        if not self.container:
            raise ValueError(
                f"cloudfront.{name}: container is required when "
                f"waf.allow_rules has header"
            )
        declared: set[str] = set()
        for c in self.container.values():
            if c.secrets:
                declared |= set(c.secrets.managed) | set(c.secrets.user)
        for header in sorted(headers):
            if header in declared:
                raise ValueError(
                    f"cloudfront.{name}: waf.allow_rules header '{header}' は "
                    f"container の secrets に既に宣言されています。"
                    f"secret は pocket が自動生成するため、別のキー名を"
                    f"使ってください。"
                )

    def _check_cloudfront_origin_verify(self, name: str, cf: CloudFront):
        if not cf.enable_origin_verify:
            return
        # origin verify は CloudFront → origin (lambda / API GW) の HTTP header で
        # 成立する。保護対象となる lambda route が無い構成では意味がない。
        if not any(route.type == "lambda" for route in cf.routes):
            raise ValueError(
                f"cloudfront.{name}: enable_origin_verify requires at least one "
                f"lambda route (the origin to protect). S3-only distributions are "
                f"already protected by OAC."
            )

    def _check_cloudfront_dedicated_origin_verify(self, name: str, cf: CloudFront):
        if not cf.dedicated_origin_verify_secret:
            return
        label = f"cloudfront.{name}: dedicated_origin_verify_secret"
        containers = sorted(self._lambda_route_containers(cf))
        if not containers:
            raise ValueError(f"{label} には lambda route が必要です。")
        if len(containers) > 1:
            raise ValueError(
                f"{label} は、lambda route が 1 つの container だけを指す cloudfront で"
                f"使えます (今の container: {', '.join(containers)})。"
            )
        container = containers[0]
        for other_name, other in self.cloudfront.items():
            if other_name == name:
                continue
            # 他の cloudfront は検証前のこともあるので、参照の形が正しい前提を置かない
            if any(
                route.type == "lambda"
                and (route.handler or "").split(".", 1)[0] == container
                for route in other.routes
            ):
                raise ValueError(
                    f"{label} の container '{container}' が "
                    f"cloudfront.{other_name} の lambda route にも載っています。"
                    f"専用の secret を使う container は、1 つの cloudfront だけに"
                    f"載せてください。"
                )
        # 専用の値は container store に置く。共有の store と同じ場所になる書式では
        # 値が分かれない
        key_format = self.project_secrets_base().pocket_key_format
        if "{namespace}" not in key_format:
            raise ValueError(
                f"{label} には、secrets.pocket_key_format に {{namespace}} が必要です "
                f"(今の書式: {key_format})。"
            )

    @model_validator(mode="after")
    def check_backup_targets(self):
        """[backup.<engine>] が指す資源の存在を検証する (fail-loud)。

        バックアップ設定は「書いたのに守られていない」が最悪の事故なので、
        対象資源が無い宣言は warning ではなくエラーで止める。
        """
        if self.backup is None:
            return self
        if self.backup.dsql is not None and self.dsql is None:
            raise ValueError("[backup.dsql] には [dsql] の宣言が必要です。")
        if self.backup.rds is not None:
            if self.rds is None:
                raise ValueError("[backup.rds] には [rds] の宣言が必要です。")
            if not self.rds.managed:
                raise ValueError(
                    "[backup.rds] は managed = true の [rds] でのみ使用できます"
                    " (既存クラスタ参照 (managed = false) のバックアップは"
                    " 参照元スタックの責務)。"
                )
        return self

    @model_validator(mode="after")
    def check_rds_vpc(self):
        if self.rds and self.rds.vpc:
            if self.rds.vpc.manage and len(self.rds.vpc.zone_suffixes) < 2:
                raise ValueError(
                    "rds requires vpc with at least 2 zone_suffixes "
                    "(DB Subnet Group needs 2+ AZs)"
                )
        return self

    @model_validator(mode="after")
    def check_rds_database_url_requires_vpc(self):
        """VPC 外 container は [rds] に到達できず POCKET_RDS_* も注入されない (KN2035)。

        rds_database_url を宣言しても DATABASE_URL が marker 値のまま残るだけなので、
        deploy 前に止める。auto_database_url は mediator で DB 種別が決まるため
        ここでは見ない。
        """
        for name, c in self.container.items():
            if c.vpc is not None or c.secrets is None:
                continue
            for key, spec in c.secrets.managed.items():
                if spec.type == "rds_database_url":
                    raise ValueError(
                        f"container.{name} は use_vpc=false のため [rds] に到達できず、"
                        f"secrets.managed.{key} (rds_database_url) は使えません。"
                        "use_vpc=true にするか、この宣言を外してください"
                    )
        return self

    @model_validator(mode="after")
    def check_scheduler_handlers(self):
        if not self.scheduler or not self.scheduler.schedules:
            return self
        if not self.container:
            raise ValueError("scheduler is configured but container is missing")
        management_handler_command = (
            "pocket.django.lambda_handlers.management_command_handler"
        )
        for key, entry in self.scheduler.schedules.items():
            try:
                _, _, handler = self.resolve_handler(entry.handler)
            except ValueError as e:
                raise ValueError(f"scheduler.schedules.{key}: {e}") from e
            if isinstance(entry, DjangoManagementScheduleEntry):
                if handler.command != management_handler_command:
                    raise ValueError(
                        f"scheduler.schedules.{key}: scheduler="
                        f"'{_DJANGO_MANAGEMENT_SCHEDULER}' requires the target "
                        f"handler '{entry.handler}' to use command="
                        f"'{management_handler_command}', "
                        f"got '{handler.command}'"
                    )
            if isinstance(entry, SqsScheduleEntry):
                if handler.sqs is None:
                    raise ValueError(
                        f"scheduler.schedules.{key}: scheduler="
                        f"'{_SQS_SCHEDULER}' requires the target handler "
                        f"'{entry.handler}' to have sqs configured"
                    )
        return self

    @model_validator(mode="after")
    def check_cloudfront_requires_s3(self):
        if self.cloudfront and not self.s3:
            raise ValueError("s3 is required when cloudfront is configured")
        for name, cf in self.cloudfront.items():
            self._check_cloudfront_entry(name, cf)
        return self

    @classmethod
    def from_toml(cls, *, stage: str):
        text = get_toml_path().read_text()
        data = tomllib.loads(text)
        cls.check_keys(data)
        cls.check_stage(stage, data)
        cls.merge_stage_data(stage, data)
        cls.remove_stages_data(stage, data)
        data["stage"] = stage
        cls.resolve_vpc(data)
        result = cls.model_validate(data)
        result._emit_advisories()
        return result

    def _emit_advisories(self) -> None:
        """検証を通った後の advisory (raise しない助言) を 1 回だけ stderr に出す。

        pydantic の mode="after" validator は再検証のたびに走るため、
        重複させたくない助言はここ (from_toml から 1 回) で出す。
        """
        for cf in self.cloudfront.values():
            for route in cf.routes:
                message = route.double_prefix_advisory()
                if message:
                    echo.warning(message)
        if self.rds and self.rds.vpc:
            if not any(c.vpc for c in self.container.values()):
                # 検証では止めない: container を外した後も [rds] / [vpc] を宣言に
                # 残して撤去できるようにする (未作成の RDS は deploy が作らずに止める)
                echo.warning(RDS_WITHOUT_VPC_CONTAINER_ADVISORY)
        if self.rds:
            for name, c in self.container.items():
                if c.vpc is None:
                    echo.warning(
                        "container.%s は use_vpc=false のため、この stage の "
                        "[rds] (private subnet 内) に到達できません。この "
                        "container には POCKET_RDS_* / DATABASE_URL (RDS) を注入"
                        "しません。この container が RDS を使わないなら問題"
                        "ありません" % name
                    )

    @classmethod
    def resolve_vpc(cls, data: dict):
        """use_vpc に基づいて container.<name>.vpc と rds.vpc を解決"""
        vpc_data = data.get("vpc")

        sections: list[tuple[str, dict]] = []
        containers = data.get("container")
        if isinstance(containers, dict):
            for name, c in containers.items():
                if isinstance(c, dict):
                    sections.append((f"container.{name}", c))
        if isinstance(data.get("rds"), dict):
            sections.append(("rds", data["rds"]))

        for label, section in sections:
            use_vpc = section.pop("use_vpc", None)
            if use_vpc is None:  # auto
                if vpc_data:
                    section["vpc"] = vpc_data
            elif use_vpc is True:
                if not vpc_data:
                    raise ValueError(
                        f"{label}.use_vpc=true ですが [vpc] が定義されていません"
                    )
                section["vpc"] = vpc_data
            # use_vpc = False: VPC を使わない

    @classmethod
    def check_keys(cls, data: dict):
        # stage は from_toml が注入するフィールドで、pocket.toml のキーではない
        valid_keys = [key for key in cls.model_fields if key != "stage"]
        valid_keys += data["general"]["stages"]
        # 旧 [awscontainer] はここで弾かず、reject_legacy_awscontainer の
        # 移行案内付きエラーに任せる
        valid_keys.append("awscontainer")
        # 廃止した [upstash] も同様に reject_removed_upstash に任せる
        valid_keys.append("upstash")
        for key in data:
            if key not in valid_keys:
                error = f"invalid key {key} in pocket.toml\n"
                error += "If it's a stage name, add it to stages."
                raise ValueError(error)

    @classmethod
    def check_stage(cls, stage: str, data: dict):
        stages = data["general"]["stages"]
        if stage not in stages:
            raise ValueError(
                f"ステージ '{stage}' は pocket.toml に定義されていません。\n"
                f"  定義済みステージ: {stages}\n"
                f"  --stage オプションまたは POCKET_DEPLOY_STAGE 環境変数を"
                f"確認してください。"
            )

    @classmethod
    def merge_stage_data(cls, stage: str, data: dict):
        _deep_merge(data, data.get(stage, {}))

    @classmethod
    def remove_stages_data(cls, stage: str, data: dict):
        for s in data["general"]["stages"]:
            data.pop(s, None)
