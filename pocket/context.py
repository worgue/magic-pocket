from __future__ import annotations

import os
import re
from functools import cached_property
from typing import Literal

from pydantic import BaseModel, computed_field, model_validator

from . import settings
from .django.context import DjangoContext
from .general_context import GeneralContext, VpcContext
from .inbound_context import InboundContext, InboundDomainContext
from .resources.aws.secretsmanager import PocketSecretIsNotReady, SecretsManager
from .resources.aws.ssm import SsmStore
from .secret_store import StoredUserSecretStore
from .settings import (
    BuildBackend,
    BuildConfig,
    ManagedSecretSpec,
    StoreType,
    UserSecretSpec,
)
from .utils import (
    camel_logical_name,
    echo,
    get_hosted_zone_id_from_domain,
    get_toml_path,
    is_runtime,
    route_logical_name,
)

# origin verify 用 managed secret の予約キー。Lambda runtime env 名にも
# なる (string secret はキー名がそのまま env 名)。pocket.django.origin_verify の
# ORIGIN_VERIFY_SECRET_ENV と一致させること。
ORIGIN_VERIFY_SECRET_KEY = "POCKET_ORIGIN_VERIFY_SECRET"  # noqa: S105 secret 値ではなくキー/env 名


# stored user secret 名の正準導出は公開 API (pocket.naming) に一元化した。
# 外部 provisioner が再実装せず import できるようにするため。後方互換のため
# `from pocket.context import user_secret_path` はこの再エクスポートで維持する。
from pocket import naming  # noqa: E402
from pocket.naming import user_secret_path  # noqa: E402,F401 (re-export)


class ApiGatewayContext(BaseModel):
    domain: str | None = None
    create_records: bool = True
    hosted_zone_id_override: str | None = None
    # この API に origin verify の Lambda authorizer を付けるか
    # (どれかの cloudfront の lambda route に載っていて、allow_direct でない)
    origin_verify: bool = False

    @computed_field
    def disable_execute_api_endpoint(self) -> bool:
        return bool(self.domain)

    @computed_field
    @cached_property
    def hosted_zone_id(self) -> str | None:
        return resolve_hosted_zone_id(
            self.domain if self.create_records else None,
            self.hosted_zone_id_override,
        )

    @classmethod
    def from_settings(
        cls, apigw: settings.ApiGateway, *, on_lambda_route: bool
    ) -> ApiGatewayContext:
        return cls(
            domain=apigw.domain,
            create_records=apigw.create_records,
            hosted_zone_id_override=apigw.hosted_zone_id_override,
            origin_verify=on_lambda_route and not apigw.allow_direct,
        )


class SqsDeadLetterAlertContext(BaseModel):
    # settings 側で dead_letter_alert は必須のため、context では
    # enabled=falseではNone、それ以外はemail/EventBridgeの監視を生成する
    email: str | None = None
    eventbridge: bool = False
    topic_name: str
    alarm_name: str


class SqsContext(BaseModel):
    retain: bool = False
    batch_size: int = 10
    message_retention_period: int = 345600
    maximum_concurrency: int = 2
    dead_letter_max_receive_count: int = 5
    dead_letter_message_retention_period: int = 1209600
    report_batch_item_failures: bool = True
    name: str
    visibility_timeout: int
    dead_letter_alert: SqsDeadLetterAlertContext | None = None

    @classmethod
    def from_settings(
        cls,
        sqs: settings.Sqs,
        *,
        resource_prefix: str,
        container: str,
        key: str,
        timeout: int,
    ) -> SqsContext:
        name = f"{resource_prefix}{container}-{key}"
        alert_ctx = None
        alert = sqs.dead_letter_alert
        # 有効時の通知先はsettingsのvalidatorが保証している
        if alert and alert.enabled:
            alert_ctx = SqsDeadLetterAlertContext(
                email=alert.email,
                eventbridge=alert.eventbridge,
                topic_name=f"{name}-dead-letter-alert",
                alarm_name=f"{name}-dead-letter-alert",
            )
        return cls(
            batch_size=sqs.batch_size,
            message_retention_period=sqs.message_retention_period,
            maximum_concurrency=sqs.maximum_concurrency,
            dead_letter_max_receive_count=sqs.dead_letter_max_receive_count,
            dead_letter_message_retention_period=sqs.dead_letter_message_retention_period,
            report_batch_item_failures=sqs.report_batch_item_failures,
            name=name,
            visibility_timeout=timeout * 6,
            dead_letter_alert=alert_ctx,
        )


class LambdaHandlerContext(BaseModel):
    command: str
    timeout: int = 30
    memory_size: int = 512
    reserved_concurrency: int | None = None
    # handler 単位の env 上書き (container 共通 envs とのマージはテンプレート側)
    envs: dict[str, str] = {}
    region: str
    apigateway: ApiGatewayContext | None = None
    sqs: SqsContext | None = None
    key: str
    function_name: str
    log_group_name: str
    export_api_domain: str | None = None

    @computed_field
    @property
    def cloudformation_cert_ref_name(self) -> str:
        return self.key.capitalize() + "Certificate"

    @classmethod
    def from_settings(
        cls,
        handler: settings.LambdaHandler,
        *,
        key: str,
        container: str,
        root: settings.Settings,
        resource_prefix: str,
    ) -> LambdaHandlerContext:
        apigw_ctx = None
        if handler.apigateway:
            apigw_ctx = ApiGatewayContext.from_settings(
                handler.apigateway,
                on_lambda_route=(container, key) in _lambda_route_handlers(root),
            )
        sqs_ctx = None
        if handler.sqs:
            sqs_ctx = SqsContext.from_settings(
                handler.sqs,
                resource_prefix=resource_prefix,
                container=container,
                key=key,
                timeout=handler.timeout,
            )
        function_name = f"{resource_prefix}{container}-{key}"
        return cls(
            command=handler.command,
            timeout=handler.timeout,
            memory_size=handler.memory_size,
            reserved_concurrency=handler.reserved_concurrency,
            envs=handler.envs,
            region=root.region,
            apigateway=apigw_ctx,
            sqs=sqs_ctx,
            key=key,
            function_name=function_name,
            log_group_name=f"/aws/lambda/{function_name}",
        )


def _lambda_route_handlers(root: settings.Settings) -> set[tuple[str, str]]:
    """cloudfront の lambda route が指す handler の (container, handler key)。"""
    return {
        settings.parse_handler_ref(route.handler)
        for cf in root.cloudfront.values()
        for route in cf.routes
        if route.type == "lambda" and route.handler
    }


class SecretsContext(BaseModel):
    store: StoreType = "sm"
    managed: dict[str, ManagedSecretSpec] = {}
    user: dict[str, UserSecretSpec] = {}
    extra_resources: list[str] = []
    require_list_secrets: bool = False
    region: str
    pocket_key: str
    stage: str
    project_name: str

    @cached_property
    def pocket_store(self):
        """storeに応じたpocket secrets操作クラスを返す"""
        if self.store == "ssm":
            return SsmStore(self)
        return SecretsManager(self)

    @cached_property
    def user_store(self):
        """stored user secret の per-name I/O (pocket_store の user secret 版)"""
        return StoredUserSecretStore(self)

    def stored_url_name(self, secret_type: str, store: str | None = None) -> str:
        """type 基準の stored URL 正準名を導出する (宣言が無くても引ける)。

        consumer の user secret 宣言に依存せず「その backend の stored URL」の
        保存先を特定するために使う (dual-declaration での source 解決 / migrate)。
        store 未指定時は secrets.store 既定 (per-type の store override は宣言で
        しか表現できないため)。
        """
        return user_secret_path(self.pocket_key, secret_type, store or self.store)

    def _ensure_sm_arn(self, resource: str):
        if resource.startswith("arn:"):
            return resource
        # SM の実 ARN は名前末尾に 6 文字のランダムサフィックスが付くため、
        # 名前指定はワイルドカード付きで許可しないと実 secret にマッチしない
        return (
            "arn:aws:secretsmanager:${AWS::Region}:${AWS::AccountId}:secret:"
            + resource
            + "-??????"
        )

    def _ensure_ssm_arn(self, resource: str):
        if resource.startswith("arn:"):
            return resource
        # 先頭 / なしのパラメータ名 (SSM としては合法) でも正しい ARN になるよう正規化
        return "arn:aws:ssm:${AWS::Region}:${AWS::AccountId}:parameter/" + (
            resource.lstrip("/")
        )

    @computed_field
    @cached_property
    def allowed_sm_resources(self) -> list[str]:
        resources: list[str] = []
        for spec in self.user.values():
            effective_store = spec.store or self.store
            if effective_store == "sm" and spec.name is not None:
                resources.append(spec.name)
        if self.managed and self.store == "sm":
            try:
                resources.append(self.pocket_store.arn)
            except PocketSecretIsNotReady:
                echo.warning(
                    "Pocket managed secrets is not ready. "
                    "The context is not complete data.\n"
                    "Use deploy command or create secrets before create awslambda."
                )
        sm_extras = [
            r
            for r in self.extra_resources
            if ":secretsmanager:" in r or not r.startswith("arn:")
        ]
        resources += sm_extras
        return [self._ensure_sm_arn(r) for r in resources if r]

    @computed_field
    @cached_property
    def allowed_ssm_resources(self) -> list[str]:
        resources: list[str] = []
        for spec in self.user.values():
            effective_store = spec.store or self.store
            if effective_store == "ssm" and spec.name is not None:
                resources.append(spec.name)
        if self.managed and self.store == "ssm":
            resources.append(
                "arn:aws:ssm:${AWS::Region}:${AWS::AccountId}:parameter/"
                + self.pocket_key
                + "/*"
            )
        ssm_extras = [r for r in self.extra_resources if ":ssm:" in r]
        resources += ssm_extras
        return [self._ensure_ssm_arn(r) for r in resources if r]

    @model_validator(mode="after")
    def check_entry(self):
        # allowed_sm_resources は pocket_store.arn (SM API) まで解決するため、
        # validator からは触らない。ここでの判定は宣言の有無だけで足りる
        has_resources = (
            any(spec.name is not None for spec in self.user.values())
            or bool(self.managed)
            or bool(self.extra_resources)
            or self.require_list_secrets
        )
        if not has_resources:
            echo.log(
                "No secret resouces are associated to lambda."
                "The data is for reference only."
            )
        return self

    @classmethod
    def from_settings(
        cls,
        secrets: settings.Secrets,
        root: settings.Settings,
        *,
        pocket_key: str | None = None,
    ) -> SecretsContext:
        """settings.Secrets から SecretsContext を組み立てる。

        pocket_key を明示すると store の保存先だけを差し替えられる
        (container store 用。user secret の正準パス導出は常に project 側の
        pocket_key で行うため、container store では user を宣言しない)。
        """
        format_vars = root.format_vars
        if pocket_key is None:
            pocket_key = secrets.pocket_key_format.format(**format_vars)

        def _resolve_user_name(key: str, spec: UserSecretSpec) -> str:
            if spec.name is not None:
                return spec.name.format(**format_vars)
            # type 指定 (stored mode): pocket が type 基準で正準名を導出する
            # (利用者は書かない)。保存 identity を type に紐付けることで、env var
            # 名 (辞書キー) のリネームや backend 付け替えで保存先が動かない。
            if spec.type is None:  # name も type も無い spec は validator が弾く
                raise RuntimeError("user secret spec has neither name nor type")
            effective_store = spec.store or secrets.store
            return user_secret_path(pocket_key, spec.type, effective_store)

        user_secrets = {
            key: spec.model_copy(update={"name": _resolve_user_name(key, spec)})
            for key, spec in secrets.user.items()
        }
        return cls(
            store=secrets.store,
            managed=secrets.managed,
            user=user_secrets,
            extra_resources=secrets.extra_resources,
            require_list_secrets=secrets.require_list_secrets,
            region=root.region,
            pocket_key=pocket_key,
            stage=root.stage,
            project_name=root.project_name,
        )


class BuildContext(BaseModel):
    backend: BuildBackend = "codebuild"
    compute_type: str = "BUILD_GENERAL1_MEDIUM"
    depot_project_id: str | None = None

    @classmethod
    def from_settings(cls, build: BuildConfig) -> BuildContext:
        return cls(
            backend=build.backend,
            compute_type=build.compute_type,
            depot_project_id=build.depot_project_id,
        )


class SesContext(BaseModel):
    from_email: str
    region: str
    configuration_set: str | None = None

    @classmethod
    def from_settings(cls, ses: settings.Ses, root: settings.Settings) -> SesContext:
        return cls(
            from_email=ses.from_email,
            region=ses.region or root.region,
            configuration_set=ses.configuration_set,
        )


def _injected_managed_specs(
    root: settings.Settings, container: str | None = None
) -> dict[str, ManagedSecretSpec]:
    """自動注入する managed secret spec (origin verify / waf allow header)。

    `container` を渡すと、その container の view に載せるものだけを返す
    (origin verify は、lambda route に載った handler を持つ container だけ。
    載っていない container の env に secret を入れると、そこに入れた middleware が
    直接の request を拒否し始めるため)。省略時は project 全体 (store に作るもの)。
    専用の origin verify の secret を使う container の分は、ここではなく container store
    の view に入れる (_container_secrets_context)。

    origin verify の検証用 secret (どれかの cloudfront に lambda route があれば
    必ず要る) と waf.allow_rules の header secret は
    managed secret として自動注入する。これにより生成 (mediator) / 保存 (SM/SSM) /
    IAM / runtime env 注入の既存経路にそのまま乗る。origin verify のキー名は
    magic-pocket の内部詳細に閉じ、waf 側は利用者宣言のキー名を使う
    (既存 secret との衝突は settings 側で検証済み)。
    """
    injected: dict[str, ManagedSecretSpec] = {}
    route_containers = {
        name for name, _key in _lambda_route_handlers(root)
    } - root.dedicated_origin_verify_containers()
    if route_containers if container is None else container in route_containers:
        injected[ORIGIN_VERIFY_SECRET_KEY] = ManagedSecretSpec(
            type="origin_verify_secret"
        )
    waf_allow_keys = sorted(
        {
            rule.header
            for cf in root.cloudfront.values()
            if cf.waf
            for rule in cf.waf.allow_rules
            if rule.header
        }
    )
    for key in waf_allow_keys:
        injected[key] = ManagedSecretSpec(type="waf_allow_secret")
    return injected


def _container_secrets_context(
    name: str, c: settings.Container, root: settings.Settings
) -> SecretsContext | None:
    """container store (`{stage}-{project}-{name}-{namespace}`) の view。

    shared = true でない managed 宣言 (container ごとに独立した値) と、cloudfront の
    dedicated_origin_verify_secret で専用にした origin verify の secret がここに
    保存される。user secret は常に project 側の参照なので含まない。
    """
    dedicated = name in root.dedicated_origin_verify_containers()
    if not (c.secrets or dedicated):
        return None
    base = c.secrets or root.project_secrets_base()
    own_managed = {key: spec for key, spec in base.managed.items() if not spec.shared}
    if dedicated:
        own_managed[ORIGIN_VERIFY_SECRET_KEY] = ManagedSecretSpec(
            type="origin_verify_secret"
        )
    if not (own_managed or base.extra_resources or base.require_list_secrets):
        return None
    secrets_settings = base.model_copy(update={"managed": own_managed, "user": {}})
    pocket_key = base.pocket_key_format.format(**root.container_format_vars(name))
    return SecretsContext.from_settings(secrets_settings, root, pocket_key=pocket_key)


def _container_shared_secrets_context(
    name: str, c: settings.Container, root: settings.Settings
) -> SecretsContext | None:
    """shared store (`{stage}-{project}-{namespace}`) の per-container view。

    この container の env / IAM に関わる shared store 側のキーを持つ:
    自宣言のうち shared = true の managed、自動注入 secret (origin verify は
    lambda route に載った handler を持つ container だけ)、
    user secret (stored mode の正準パスは project 単位)。
    """
    injected = _injected_managed_specs(root, name)
    if not (c.secrets or injected):
        return None
    base = c.secrets or root.project_secrets_base()
    shared_managed = {key: spec for key, spec in base.managed.items() if spec.shared}
    secrets_settings = base.model_copy(
        update={
            "managed": {**shared_managed, **injected},
            # extra_resources / require_list_secrets は container store 側の
            # view で扱う (二重付与を避ける)
            "extra_resources": [],
            "require_list_secrets": False,
        }
    )
    if not (secrets_settings.managed or secrets_settings.user):
        return None
    return SecretsContext.from_settings(secrets_settings, root)


def _project_secrets_context(root: settings.Settings) -> SecretsContext | None:
    """shared store (project 共有) の union view。

    全 container の shared 宣言 + 自動注入 + user secret の union。mediator の
    生成 / cleanup と参照系 CLI が shared store を扱うときの正。container store
    側は ContainerContext.secrets (per-container view) が正。
    """
    injected = _injected_managed_specs(root)
    declared = [c.secrets for c in root.container.values() if c.secrets]
    # 専用の origin verify だけのときも空の view を返す (専用にする前に作った共有の値を
    # 掃除・destroy できるようにする)
    if not (declared or injected or root.dedicated_origin_verify_containers()):
        return None
    managed: dict[str, ManagedSecretSpec] = {}
    user: dict[str, settings.UserSecretSpec] = {}
    for s in declared:
        # 同名 key の spec 一致は settings 側で検証済み (先勝ちで問題ない)
        for key, spec in s.managed.items():
            if spec.shared:
                managed.setdefault(key, spec)
        for key, spec in s.user.items():
            user.setdefault(key, spec)
    # shared 宣言が 1 つも無くても view を返す (mediator が旧 project パスからの
    # copy-on-missing 移行や orphan cleanup で shared store を扱うため)
    secrets_settings = root.project_secrets_base().model_copy(
        update={
            "managed": {**managed, **injected},
            "user": user,
        }
    )
    return SecretsContext.from_settings(secrets_settings, root)


class ContainerIamContext(BaseModel):
    # [dsql] があるときに付ける接続の権限 (s3 / route53 の宣言は use_s3 / use_route53 に
    # 反映済み)
    dsql: Literal["admin", "connect", "none"] = "admin"
    # external_roles のとき、この container 専用の role を使うか
    dedicated_role: bool = False
    managed_policy_arns: list[str] = []
    inline_policies: dict[str, dict] = {}


class ContainerContext(BaseModel):
    name: str
    vpc: VpcContext | None = None
    # container store ({stage}-{project}-{name}-{namespace}) の view。
    # shared = true でない managed 宣言 (container 独立の値) と、専用の origin verify の
    # secret を持つ
    secrets: SecretsContext | None = None
    # shared store ({stage}-{project}-{namespace}) の per-container view。
    # 自宣言の shared managed + 自動注入 + user secret を持つ
    shared_secrets: SecretsContext | None = None
    dockerfile_path: str
    envs: dict[str, str] = {}
    signing_key_imports: dict[str, str] = {}
    inbound: dict[str, InboundContext] = {}
    platform: str = "linux/amd64"
    django: DjangoContext | None = None
    region: str
    slug: str
    stage: str
    namespace: str
    resource_prefix: str
    handlers: dict[str, LambdaHandlerContext] = {}
    ecr_name: str
    # ecr_name が toml で明示指定されたか。明示時は他 stage と共有の可能性があるため
    # destroy で repo を削除しない判断に使う。
    ecr_name_overridden: bool = False
    # promote (再ビルドなし deploy) 時に CLI が設定する実行時フラグ。toml からは
    # 読まない。設定時は build せず :<hash> image へ :<stage> タグを移して deploy する。
    promote_commit_hash: str | None = None
    use_s3: bool
    use_ses: bool = False
    use_route53: bool = False
    use_sqs: bool = False
    use_efs: bool = False
    permissions_boundary: str | None = None
    iam: ContainerIamContext = ContainerIamContext()
    # [iam] external_roles。role を作らず既存 role を名前で参照する
    external_roles: bool = False
    # external_roles の role 名の prefix ({stage}-{project}-{iam.namespace}-)
    external_role_prefix: str = ""
    efs_local_mount_path: str = ""
    build: BuildContext = BuildContext()
    # origin verify の Lambda authorizer (container ごとに 1 つ)。作るのは
    # use_origin_verify のときだけ
    origin_verify_function_name: str
    origin_verify_log_group_name: str
    # origin verify の secret が container store にあるか (cloudfront の
    # dedicated_origin_verify_secret)。false なら shared store
    dedicated_origin_verify: bool = False

    @computed_field
    @property
    def use_origin_verify(self) -> bool:
        """origin verify の authorizer を付ける handler が 1 つでもあるか。"""
        return any(
            h.apigateway is not None and h.apigateway.origin_verify
            for h in self.handlers.values()
        )

    @computed_field
    @property
    def lambda_architecture(self) -> str:
        """Lambda の Architectures 値。build platform から導出して必ず一致させる。

        CFn テンプレートが Architectures を出さないと Lambda は常に x86_64 で作成
        され、arm64 イメージが exec format error (Runtime.InvalidEntrypoint) で
        INIT 失敗する。
        """
        return "arm64" if self.platform == "linux/arm64" else "x86_64"

    def secrets_views(self) -> list[SecretsContext]:
        """この container が読む store view の一覧 (container store → shared store)。"""
        return [sc for sc in (self.secrets, self.shared_secrets) if sc is not None]

    @computed_field
    @property
    def allowed_sm_resources(self) -> list[str]:
        """IAM 許可対象の SM ARN (container store + shared store の合算)。"""
        result: list[str] = []
        for sc in self.secrets_views():
            for arn in sc.allowed_sm_resources:
                if arn not in result:
                    result.append(arn)
        return result

    @computed_field
    @property
    def allowed_ssm_resources(self) -> list[str]:
        """IAM 許可対象の SSM ARN (container store + shared store の合算)。"""
        result: list[str] = []
        for sc in self.secrets_views():
            for arn in sc.allowed_ssm_resources:
                if arn not in result:
                    result.append(arn)
        return result

    @computed_field
    @property
    def require_list_secrets(self) -> bool:
        return any(sc.require_list_secrets for sc in self.secrets_views())

    @computed_field
    @property
    def inbound_runtime_config(self) -> dict:
        return {name: inlet.runtime_config for name, inlet in self.inbound.items()}

    @classmethod
    def from_settings(
        cls, name: str, c: settings.Container, root: settings.Settings
    ) -> ContainerContext:
        resource_prefix = root.resource_prefix

        vpc_ctx = None
        if c.vpc:
            vpc_ctx = VpcContext.from_settings(c.vpc, root.general)

        secrets_ctx = _container_secrets_context(name, c, root)
        shared_secrets_ctx = _container_shared_secrets_context(name, c, root)

        handlers = {}
        use_route53 = False
        use_sqs = False
        for key, handler in c.handlers.items():
            handlers[key] = LambdaHandlerContext.from_settings(
                handler,
                key=key,
                container=name,
                root=root,
                resource_prefix=resource_prefix,
            )
            if handler.apigateway:
                use_route53 = True
            if handler.sqs:
                use_sqs = True

        use_efs = False
        efs_local_mount_path = ""
        if c.vpc and c.vpc.efs:
            use_efs = True
            efs_local_mount_path = c.vpc.efs.local_mount_path

        django_ctx = None
        if c.django:
            django_ctx = DjangoContext.from_settings(c.django, root=root, container=c)

        origin_verify_function_name = f"{resource_prefix}origin-verify-{name}"

        return cls(
            name=name,
            vpc=vpc_ctx,
            secrets=secrets_ctx,
            shared_secrets=shared_secrets_ctx,
            dockerfile_path=c.dockerfile_path,
            envs=c.envs,
            platform=c.platform,
            django=django_ctx,
            region=root.region,
            slug=root.slug,
            stage=root.stage,
            namespace=root.namespace,
            resource_prefix=resource_prefix,
            handlers=handlers,
            ecr_name=c.ecr_name or f"{resource_prefix}{name}-lambda",
            ecr_name_overridden=c.ecr_name is not None,
            use_s3=root.s3 is not None and c.iam.s3,
            use_ses=root.ses is not None,
            use_route53=use_route53 and c.iam.route53,
            use_sqs=use_sqs,
            use_efs=use_efs,
            permissions_boundary=(
                os.environ.get("POCKET_PERMISSIONS_BOUNDARY_ARN")
                or c.permissions_boundary
            ),
            iam=ContainerIamContext(
                dsql=c.iam.dsql,
                dedicated_role=c.iam.dedicated_role,
                managed_policy_arns=c.iam.managed_policy_arns,
                inline_policies=c.iam.inline_policies,
            ),
            external_roles=root.iam.external_roles,
            external_role_prefix=root.external_role_prefix,
            efs_local_mount_path=efs_local_mount_path,
            build=BuildContext.from_settings(c.build),
            origin_verify_function_name=origin_verify_function_name,
            origin_verify_log_group_name=f"/aws/lambda/{origin_verify_function_name}",
            dedicated_origin_verify=name in root.dedicated_origin_verify_containers(),
        )


class NeonContext(BaseModel):
    pg_version: int = 15
    project_name: str
    branch_name: str
    # branch_name が設定で明示されたか。False (未指定 = default branch fallback) の
    # とき、provisioning 側は stage 名 branch の存在を確認して警告する (0.5.0 の
    # デフォルト変更 [stage 名 → default branch] を跨ぐ移行での誤 branch 接続対策)。
    branch_name_specified: bool = True
    stage: str | None = None
    parent_branch_name: str | None = None
    name: str
    role_name: str

    @classmethod
    def from_settings(cls, neon: settings.Neon, root: settings.Settings) -> NeonContext:
        format_vars = root.format_vars
        return cls(
            pg_version=neon.pg_version,
            project_name=neon.project_name,
            branch_name=(neon.branch_name or "main").format(**format_vars),
            branch_name_specified=neon.branch_name is not None,
            stage=root.stage,
            parent_branch_name=(
                neon.parent_branch_name.format(**format_vars)
                if neon.parent_branch_name
                else None
            ),
            name=root.project_name,
            role_name=root.project_name,
        )


class TiDbContext(BaseModel):
    """[tidb] が宣言されている目印 (Django の DB engine を django_tidb にする)。"""


def _permissions_boundary(root: settings.Settings) -> str | None:
    """IAM ロール作成時に付与する boundary (dsql / backup のサービスロール共通)。

    複数 container が boundary を宣言している場合は名前順で最初の宣言を使う
    (boundary は account 側の制約で、実運用では全 container 同値になる)。
    """
    env = os.environ.get("POCKET_PERMISSIONS_BOUNDARY_ARN")
    if env:
        return env
    for name in sorted(root.container):
        boundary = root.container[name].permissions_boundary
        if boundary:
            return boundary
    return None


class BackupRuleContext(BaseModel):
    """backup plan の 1 rule (GFS の 1 階層)。"""

    name: str  # "daily" | "weekly" | "monthly" (plan 内の RuleName)
    schedule_expression: str  # cron(...)
    delete_after_days: int
    cold_storage_after_days: int = 0  # 0 = cold storage へ移動しない (rds は常に 0)


def _backup_vault_name(root: settings.Settings) -> str:
    """pocket 管理の backup vault 名。e.g) dev-myprj-pocket-backup

    0.36 以前は account 共有の固定名 (pocket-backup) だったが、所有者のいない
    共有物になるため stage 単位に改めた。
    """
    return f"{root.resource_prefix}backup"


def _backup_role_name(root: settings.Settings) -> str:
    """AWS Backup サービスロール名。e.g) dev-myprj-pocket-backup-role

    external_roles では利用者が作る種別単位の role ({external_role_prefix}backup-role)。
    """
    if root.iam.external_roles:
        return f"{root.external_role_prefix}backup-role"
    return f"{root.resource_prefix}backup-role"


class BackupPlanContext(BaseModel):
    """エンジン 1 つ分の backup plan (rule 構成がエンジンごとに違うため分ける)。"""

    service: Literal["dsql", "rds"]
    # plan / selection 名。e.g) dev-myprj-pocket-backup-dsql
    plan_name: str
    rules: list[BackupRuleContext]

    @property
    def monthly_delete_after_days(self) -> int:
        """最長保持 (monthly) の日数。オンデマンド backup の保持継承に使う。"""
        return max(rule.delete_after_days for rule in self.rules)

    @classmethod
    def from_settings(
        cls,
        service: Literal["dsql", "rds"],
        plan: settings.DsqlBackupPlan | settings.RdsBackupPlan,
        root: settings.Settings,
    ) -> BackupPlanContext:
        rules = []
        for name in ("daily", "weekly", "monthly"):
            rule = getattr(plan, name, None)
            if rule is None:
                continue
            rules.append(
                BackupRuleContext(
                    name=name,
                    schedule_expression=f"cron({rule.cron})",
                    delete_after_days=rule.delete_after_days,
                    cold_storage_after_days=getattr(rule, "cold_storage_after_days", 0),
                )
            )
        return cls(
            service=service,
            plan_name=f"{root.resource_prefix}backup-{service}",
            rules=rules,
        )


class BackupContext(BaseModel):
    """[backup] (DB 層の定期バックアップ = AWS Backup の backup plan)。

    stage に AWS ネイティブ DB (dsql / managed rds) がある場合だけ構築される。
    [backup] 未宣言でも構築される (destroy が過去に宣言されていた plan の掃除と
    recovery point 残存の案内を担うため、plan 名を導出できる必要がある)。
    plans には宣言されたエンジンの plan だけが入る (未宣言なら空)。
    """

    region: str
    # pocket 管理の vault / サービスロール名 (stage 単位)
    vault_name: str
    role_name: str
    # バックアップデータ (recovery point) の削除を pocket に許可するか
    deletable: bool = False
    # cron を解釈するタイムゾーン (全 rule 共通)
    timezone: str = "UTC"
    # 宣言されたエンジンの plan (deploy が provision する対象)
    plans: list[BackupPlanContext] = []
    # stage に存在しうる全 plan 名 (destroy の掃除対象。宣言を外した後も消せる
    # よう、宣言ではなく資源の有無から導出する。旧形式名も含む)
    cleanup_plan_names: list[str] = []
    # 0.27 以前の plan 名 ({prefix}dsql-backup)。0.28.0 の改名でどのコードからも
    # 参照されなくなり、残存すると新 plan と二重にバックアップが走るため、
    # deploy 時にも見つけ次第削除する (改名互換。いずれ削除予定)
    legacy_plan_names: list[str] = []
    # AWS Backup サービスロールを ensure する際に付与する boundary
    # (sandbox アカウント等、ロール作成に boundary が必須の環境用)
    permissions_boundary: str | None = None
    # [iam] external_roles。サービスロールを作らず既存 role を名前で参照する
    external_roles: bool = False

    @property
    def declared(self) -> bool:
        return bool(self.plans)

    def plan_for(self, service: str) -> BackupPlanContext | None:
        for plan in self.plans:
            if plan.service == service:
                return plan
        return None

    @classmethod
    def from_settings(
        cls, backup: settings.Backup | None, root: settings.Settings
    ) -> BackupContext:
        plans: list[BackupPlanContext] = []
        if backup and backup.dsql:
            plans.append(BackupPlanContext.from_settings("dsql", backup.dsql, root))
        if backup and backup.rds:
            plans.append(BackupPlanContext.from_settings("rds", backup.rds, root))
        cleanup_plan_names = []
        legacy_plan_names = []
        if root.dsql:
            cleanup_plan_names.append(f"{root.resource_prefix}backup-dsql")
            legacy_plan_names.append(f"{root.resource_prefix}dsql-backup")
        if root.rds and root.rds.managed:
            cleanup_plan_names.append(f"{root.resource_prefix}backup-rds")
        return cls(
            region=root.region,
            vault_name=_backup_vault_name(root),
            role_name=_backup_role_name(root),
            deletable=backup.deletable if backup else False,
            timezone=backup.timezone if backup else "UTC",
            plans=plans,
            cleanup_plan_names=cleanup_plan_names + legacy_plan_names,
            legacy_plan_names=legacy_plan_names,
            permissions_boundary=_permissions_boundary(root),
            external_roles=root.iam.external_roles,
        )


class DsqlContext(BaseModel):
    region: str
    tag_name: str  # Name タグで検索するための識別名
    # オンデマンド backup / restore が使う pocket 管理の vault / サービスロール名
    # (BackupContext と同じ stage 単位の名前)
    backup_vault_name: str
    backup_role_name: str
    deletion_protection: bool = False
    # [backup.dsql] が宣言されているときの参照 (未宣言なら None)。plan の
    # provisioning は Context.backup (Backup resource) の責務で、ここでは
    # オンデマンド backup の保持日数継承と deploy_init の無防備警告の判定に使う
    backup: BackupPlanContext | None = None
    # endpoint の publish 先 (stored user secret の type 基準正準パス)。DSQL は
    # cluster identifier が AWS 自動生成で endpoint を naming から導出できないため、
    # deploy が作成記録としてここへ endpoint を書き込む。空文字なら publish しない
    endpoint_secret_name: str = ""
    endpoint_secret_store: StoreType = "sm"  # noqa: S105 保存先種別であって secret 値ではない
    # AWS Backup サービスロールを ensure する際に付与する boundary
    # (sandbox アカウント等、ロール作成に boundary が必須の環境用)
    permissions_boundary: str | None = None
    # [iam] external_roles。サービスロールを作らず既存 role を名前で参照する
    external_roles: bool = False

    @classmethod
    def from_settings(cls, dsql: settings.Dsql, root: settings.Settings) -> DsqlContext:
        resource_prefix = root.resource_prefix
        # publish 先は stored user secret 機構 (pocket_key / store) に相乗りする。
        # secrets 未設定でも publish はする (その場合は既定の sm / 既定 key format)。
        # store 設定は project 共有 (全 container で一致検証済み)
        secrets = root.project_secrets_base()
        pocket_key = secrets.pocket_key_format.format(**root.format_vars)
        return cls(
            region=root.region,
            tag_name=f"{resource_prefix}dsql",
            backup_vault_name=_backup_vault_name(root),
            backup_role_name=_backup_role_name(root),
            deletion_protection=dsql.deletion_protection,
            backup=(
                BackupPlanContext.from_settings("dsql", root.backup.dsql, root)
                if root.backup and root.backup.dsql
                else None
            ),
            endpoint_secret_name=user_secret_path(
                pocket_key, naming.DSQL_ENDPOINT, secrets.store
            ),
            endpoint_secret_store=secrets.store,
            permissions_boundary=_permissions_boundary(root),
            external_roles=root.iam.external_roles,
        )


class RdsContext(BaseModel):
    managed: bool = True
    vpc: VpcContext | None = None
    min_capacity: float = 0.5
    max_capacity: float = 2.0
    snapshot_identifier: str | None = None
    # 自動バックアップ (PITR) の保持日数。settings 既定は 35 日 (AWS 既定の
    # 1 日ではなくネイティブ上限)。managed = false では参照されない
    backup_retention_days: int = 35
    region: str
    cluster_identifier: str = ""
    instance_identifier: str = ""
    database_name: str = ""
    master_username: str = "postgres"
    subnet_group_name: str = ""
    security_group_name: str = ""
    slug: str = ""
    password_strategy: str = "aws-managed"  # noqa: S105 戦略名/保存先種別であって secret 値ではない
    # aws-managed のローテーション窓 (UTC)。None なら pocket は窓に触れない
    rotation_schedule: str | None = None
    rotation_duration: str | None = None
    # password_strategy = "static" 用: pocket が生成・保存する認証情報の名前
    # (secret_store=sm なら Secrets Manager の secret 名、ssm なら SSM パラメータ名)
    credentials_secret_name: str = ""
    # static 認証情報の保存先。container secrets.store のトグルに従う。
    # aws-managed では常に RDS マネージド secret (sm) なので参照されない。
    secret_store: StoreType = "sm"  # noqa: S105 戦略名/保存先種別であって secret 値ではない
    # managed = false 用
    secret_arn: str | None = None
    security_group_id: str | None = None

    @classmethod
    def from_settings(cls, rds: settings.Rds, root: settings.Settings) -> RdsContext:
        if not rds.managed:
            return cls(
                managed=False,
                region=root.region,
                secret_arn=rds.secret_arn,
                security_group_id=rds.security_group_id,
            )
        if not rds.vpc:
            raise RuntimeError("rds.vpc must be resolved by resolve_vpc")
        vpc_ctx = VpcContext.from_settings(rds.vpc, root.general)
        resource_prefix = root.resource_prefix
        # 他リソース名 (resource_prefix = {stage}-{project}) と順序を揃えて
        # "{stage}_{project}"。rds.database で明示上書き可 (既存クラスタ参照 /
        # snapshot 復元で実 DB 名を指す必要がある場合)。
        database_name = rds.database or f"{root.stage}_{root.project_name}".replace(
            "-", "_"
        )
        # static パスワードの保存先は container secrets.store に合わせる
        # (未設定時は "sm"。store は project 共有で全 container 一致検証済み)。
        secret_store: StoreType = root.project_secrets_base().store  # noqa: S105 戦略名/保存先種別であって secret 値ではない
        return cls(
            vpc=vpc_ctx,
            min_capacity=rds.min_capacity,
            max_capacity=rds.max_capacity,
            snapshot_identifier=rds.snapshot_identifier,
            backup_retention_days=rds.backup.retention_days,
            region=root.region,
            cluster_identifier=f"{resource_prefix}aurora",
            instance_identifier=f"{resource_prefix}aurora-1",
            database_name=database_name,
            subnet_group_name=f"{resource_prefix}aurora",
            security_group_name=f"{resource_prefix}aurora-rds",
            slug=root.slug,
            password_strategy=rds.password_strategy,
            rotation_schedule=rds.rotation_schedule,
            rotation_duration=rds.rotation_duration,
            credentials_secret_name=f"{resource_prefix}aurora-credentials",
            secret_store=secret_store,
        )


def resolve_hosted_zone_id(domain: str | None, override: str | None) -> str | None:
    """hosted zone ID を解決する (override 優先 → domain から検索 → None)。

    ApiGateway / RedirectFrom / CloudFront で同じ解決を共有する
    (以前は 3 クラスに別実装され判定順も不一致だった)。
    """
    if override:
        return override
    if not domain:
        return None
    return get_hosted_zone_id_from_domain(domain)


def _camel(key: str) -> str:
    """schedule entry key を CFn logical ID 用 CamelCase に変換する"""
    return camel_logical_name(key)


def _kebab(key: str) -> str:
    """schedule entry key を物理名 (kebab-case) に変換する"""
    return re.sub(r"[^a-z0-9]+", "-", key.lower()).strip("-")


class ScheduleEntryContext(BaseModel):
    key: str
    scheduler: str
    handler: str
    schedule_expression: str
    name: str
    yaml_key: str
    input_json: str

    @computed_field
    @property
    def is_django_management(self) -> bool:
        return self.scheduler == "pocket.django.management_lambda_scheduler"

    @computed_field
    @property
    def is_sqs(self) -> bool:
        return self.scheduler == "pocket.sqs_scheduler"

    @classmethod
    def from_settings(
        cls,
        key: str,
        entry: settings.ScheduleEntry,
        *,
        resource_prefix: str,
        local_handler: str,
    ) -> ScheduleEntryContext:
        import json

        if isinstance(entry, settings.DjangoManagementScheduleEntry):
            input_payload: dict = {"manage": entry.manage}
        elif isinstance(entry, settings.SqsScheduleEntry):
            input_payload = entry.message
        else:
            input_payload = entry.input
        return cls(
            key=key,
            scheduler=entry.scheduler,
            # container stack template 内の論理参照に使うため、dotted 参照ではなく
            # container ローカルの handler key を保持する
            handler=local_handler,
            schedule_expression=entry.schedule_expression,
            name=f"{resource_prefix}{_kebab(key)}",
            yaml_key=_camel(key),
            input_json=json.dumps(input_payload, ensure_ascii=False),
        )


class SchedulerContext(BaseModel):
    """container 1 つ分の scheduler (entry は handler の属する container に配置)。"""

    schedules: list[ScheduleEntryContext] = []
    role_name: str
    invoked_function_arns: list[str] = []
    # sqs_scheduler entry が SendMessage する queue の ARN (${AWS::AccountId} を
    # 含む Fn::Sub 形式)。scheduler role の policy Resource に使う。queue 名から
    # 組み立てるのは、role を stack の外で事前に作れるようにするため
    sqs_queue_arns: list[str] = []

    @computed_field
    @property
    def has_schedules(self) -> bool:
        return bool(self.schedules)

    @classmethod
    def from_settings(
        cls,
        scheduler: settings.Scheduler,
        *,
        root: settings.Settings,
        container_name: str,
        container_ctx: ContainerContext,
    ) -> SchedulerContext:
        resource_prefix = container_ctx.resource_prefix
        # この container の handler を指す entry だけを対象にする
        entries: list[tuple[str, settings.ScheduleEntry, str]] = []
        for key, entry in scheduler.schedules.items():
            c_name, h_key = settings.parse_handler_ref(entry.handler)
            if c_name == container_name:
                entries.append((key, entry, h_key))
        schedules = [
            ScheduleEntryContext.from_settings(
                key, entry, resource_prefix=resource_prefix, local_handler=h_key
            )
            for key, entry, h_key in entries
        ]
        # Lambda invoke 対象は Lambda を直接 invoke する entry の handler のみ。
        # sqs_scheduler entry は queue へ SendMessage するだけなので含めない
        invoked_handlers = {
            h_key
            for _key, entry, h_key in entries
            if not isinstance(entry, settings.SqsScheduleEntry)
        }
        invoked_function_arns = sorted(
            f"arn:aws:lambda:{root.region}:${{AWS::AccountId}}:function:"
            + container_ctx.handlers[h].function_name
            for h in invoked_handlers
            if h in container_ctx.handlers
        )
        sqs_handlers = {
            h_key
            for _key, entry, h_key in entries
            if isinstance(entry, settings.SqsScheduleEntry)
        }
        sqs_queue_arns = sorted(
            f"arn:aws:sqs:{root.region}:${{AWS::AccountId}}:{sqs.name}"
            for h in sqs_handlers
            if h in container_ctx.handlers
            and (sqs := container_ctx.handlers[h].sqs) is not None
        )
        return cls(
            schedules=schedules,
            # external_roles では種別単位の role (全 container 共用) を使う。CFn が
            # 持つ既存 role と名前が違うので、切替時に CFn が旧 role を消す間も新 role
            # が使える
            role_name=(
                f"{root.external_role_prefix}scheduler-role"
                if root.iam.external_roles
                else f"{resource_prefix}{container_name}-scheduler"
            ),
            invoked_function_arns=invoked_function_arns,
            sqs_queue_arns=sqs_queue_arns,
        )


class S3CorsContext(BaseModel):
    methods: list[str]
    cloudfront_names: list[str]


class S3LifecycleRuleContext(BaseModel):
    id: str
    prefix: str
    expiration_days: int | None = None
    noncurrent_version_expiration_days: int | None = None


class S3Context(BaseModel):
    region: str
    bucket_name: str
    cors: S3CorsContext | None = None
    versioning: bool = False
    lifecycle_rules: list[S3LifecycleRuleContext] = []

    @classmethod
    def from_settings(cls, s3: settings.S3, root: settings.Settings) -> S3Context:
        cors_ctx = None
        if s3.cors:
            cf_names = (
                s3.cors.cloudfront
                if isinstance(s3.cors.cloudfront, list)
                else [s3.cors.cloudfront]
            )
            cors_ctx = S3CorsContext(
                methods=s3.cors.methods,
                cloudfront_names=cf_names,
            )
        lifecycle_ctxs = [
            S3LifecycleRuleContext(
                id=rule.id,
                prefix=rule.prefix,
                expiration_days=rule.expiration_days,
                noncurrent_version_expiration_days=rule.noncurrent_version_expiration_days,
            )
            for rule in s3.lifecycle_rules
        ]
        return cls(
            region=root.region,
            bucket_name=s3.bucket_name(root.format_vars),
            cors=cors_ctx,
            versioning=s3.versioning,
            lifecycle_rules=lifecycle_ctxs,
        )


class RedirectFromContext(BaseModel):
    domain: str
    hosted_zone_id_override: str | None = None

    @computed_field
    @property
    def yaml_key(self) -> str:
        # CFn 論理 ID は英数字のみ。domain.split(".") + capitalize() だけだと
        # ハイフン等の非英数字が残り Template format error になるため、_camel で
        # 非英数字を境界にして除去する (RouteContext / _camel と同じ扱いに揃える)。
        return _camel(self.domain)

    @computed_field
    @cached_property
    def hosted_zone_id(self) -> str | None:
        return resolve_hosted_zone_id(self.domain, self.hosted_zone_id_override)

    @classmethod
    def from_settings(cls, rf: settings.RedirectFrom) -> RedirectFromContext:
        return cls(
            domain=rf.domain,
            hosted_zone_id_override=rf.hosted_zone_id_override,
        )


class RouteContext(BaseModel):
    type: Literal["s3", "lambda"] = "s3"
    handler: str | None = None
    path_pattern: str = ""
    is_default: bool = False
    is_spa: bool = False
    versioning: settings.Versioning | None = None
    spa_fallback_html: str = "index.html"
    versioned_max_age: int = 60 * 60 * 24 * 365
    ref: str = ""
    signed: bool = False
    # build_cmd はアップロード前に pocket が実行するコマンド (settings.RouteBuild.cmd)。
    # upload_dir はアップロード対象 dir で、build 宣言時は build.dir、
    # upload_dir 宣言時 (外部ビルド) はそのまま、を正規化して持つ。
    build_cmd: str | None = None
    upload_dir: str | None = None
    # アップロード時に今回の成果物に無い S3 key を消すか。None は resolve_delete_stale
    # が versioning で解決する。content_hash は内容 hash 付きの名前で上書き衝突が
    # 無いため既定で消さない: deploy 前から開いたままの画面が遅延ロードする旧版
    # chunk や、旧 image へのロールバック時の JS / CSS が 404 にならない (KN2009)。
    # deploy_hash / 無印は同じ key を上書きするので従来どおり消す。
    delete_stale: bool | None = None
    origin_path: str = ""
    require_token: bool = False
    login_path: str = "/api/auth/login"
    # object_hash の入力と map (settings.Route.sources / map)。cloudfront_name は
    # map の既定パスと S3 上の metadata prefix の導出に使う
    cloudfront_name: str = ""
    sources: list[settings.StaticSource] = []
    map: str | None = None

    @model_validator(mode="after")
    def resolve_delete_stale(self):
        if self.delete_stale is None:
            # object_hash は deploy が upload しない (消す対象が無い)
            self.delete_stale = self.versioning not in ("content_hash", "object_hash")
        return self

    @computed_field
    @property
    def is_lambda(self) -> bool:
        return self.type == "lambda"

    @computed_field
    @property
    def is_content_hash(self) -> bool:
        return self.versioning == "content_hash"

    @computed_field
    @property
    def is_deploy_hash(self) -> bool:
        return self.versioning == "deploy_hash"

    @computed_field
    @property
    def is_object_hash(self) -> bool:
        return self.versioning == "object_hash"

    @computed_field
    @property
    def key_prefix(self) -> str:
        """S3 の key prefix (末尾 / 付き。空なら bucket 直下)。

        origin_path 指定時は OriginPath として付くので origin_path + path_pattern の
        prefix、省略時は path_pattern の prefix だけ。deploy の upload と同じ導出。
        """
        prefix = (self.origin_path + self.path_pattern.rstrip("/*")).lstrip("/")
        return prefix + "/" if prefix else ""

    @computed_field
    @property
    def url_prefix(self) -> str:
        """配信 URL の path prefix (末尾 / 付き。catch-all なら "/")。"""
        return self.path_pattern.rstrip("/*") + "/"

    @computed_field
    @property
    def static_meta_prefix(self) -> str:
        """object_hash の release 表と current ポインタを置く S3 prefix。

        bucket 直下の `.pocket/` 配下で、どの route の key prefix にも含まれない
        (route は prefix を要し、origin_path = "/" は不可) ので CloudFront から
        到達しない。
        """
        return ".pocket/static/%s/%s/" % (self.cloudfront_name, self.name)

    @computed_field
    @property
    def map_path(self) -> str:
        """map ファイルの pocket.toml からの相対パス。"""
        if self.map:
            return self.map
        return "pocket_static/%s-%s.map" % (self.cloudfront_name, self.name)

    @computed_field
    @property
    def name(self) -> str:
        if self.path_pattern and self.path_pattern[0] != "/":
            raise RuntimeError("Should be validated in settings")
        # 一意性は settings.CloudFront.check_logical_id_uniqueness が同じ導出で検証する
        return route_logical_name(self.path_pattern)

    @computed_field
    @property
    def yaml_key(self) -> str:
        return "".join([s.capitalize() for s in self.name.split("-")])

    @classmethod
    def from_settings(
        cls, route: settings.Route, *, cloudfront_name: str = ""
    ) -> RouteContext:
        return cls(
            cloudfront_name=cloudfront_name,
            sources=route.sources,
            map=route.map,
            type=route.type,
            handler=route.handler,
            path_pattern=route.path_pattern,
            is_default=route.is_default,
            is_spa=route.is_spa,
            versioning=route.versioning,
            spa_fallback_html=route.spa_fallback_html,
            versioned_max_age=route.versioned_max_age,
            ref=route.ref,
            signed=route.signed,
            build_cmd=route.build.cmd if route.build else None,
            upload_dir=route.build.dir if route.build else route.upload_dir,
            delete_stale=route.delete_stale,
            origin_path=route.origin_path or "",
            require_token=route.require_token,
            login_path=route.login_path,
        )


# waf.allow_rules の header 判定に使う固定リクエストヘッダ名。呼び手 (CI 等) は
# managed secret の値をこのヘッダに載せる。宣言可能にせず固定 (実装・利用の単純さ優先)。
WAF_ALLOW_HEADER_NAME = "x-pocket-waf-allow"


class _CloudFrontWafPathMatch(BaseModel):
    """WAF ルールの path 一致 (allow_rules / rate_limits 共通)。"""

    path: str | None = None

    # 末尾 '*' は prefix 一致、それ以外は完全一致 (settings で検証済み)
    @computed_field
    @property
    def path_positional_constraint(self) -> str:
        if self.path and self.path.endswith("*"):
            return "STARTS_WITH"
        return "EXACTLY"

    @computed_field
    @property
    def path_search_string(self) -> str:
        if not self.path:
            return ""
        return self.path[:-1] if self.path.endswith("*") else self.path


class CloudFrontWafAllowRuleContext(_CloudFrontWafPathMatch):
    header: str | None = None


class CloudFrontWafRateLimitContext(_CloudFrontWafPathMatch):
    limit: int
    window_sec: int
    action: str


class CloudFrontWafContext(BaseModel):
    enable_ip_set: bool = True
    managed_rule_groups: list[str] = []
    allow_rules: list[CloudFrontWafAllowRuleContext] = []
    rate_limits: list[CloudFrontWafRateLimitContext] = []

    @computed_field
    @property
    def header_secret_keys(self) -> list[str]:
        return sorted({r.header for r in self.allow_rules if r.header})


class CloudFrontContext(BaseModel):
    name: str
    region: str
    s3_region: str
    stage: str
    domain: str | None = None
    hosted_zone_id_override: str | None = None
    slug: str
    bucket_name: str
    resource_prefix: str
    redirect_from: list[RedirectFromContext] = []
    routes: list[RouteContext] = []
    signing_key: str | None = None
    token_secret: str | None = None
    # distribution 全体に Basic 認証を掛ける managed secret のキー名
    basic_auth: str | None = None
    api_origins: dict[str, str] = {}
    managed_assets: str | None = None
    deploy_hash: str = ""
    waf: CloudFrontWafContext | None = None
    # lambda route の origin に secret header を付けるか (lambda route があれば常に
    # true。設定の enable_origin_verify と handler の allow_direct には依らない)
    enable_origin_verify: bool = False

    @computed_field
    @property
    def yaml_key(self) -> str:
        return "".join([s.capitalize() for s in self.slug.split("-")])

    @computed_field
    @property
    def bucket_policy_prefix(self) -> str:
        # CloudFront OAC に読取許可する S3 prefix。各 S3 route が CloudFront から
        # 参照されるときの top prefix を集める。origin_path 指定時はそれが OriginPath
        # として付くので origin_path が top prefix。origin_path 省略時は OriginPath 無し
        # で path_pattern がそのまま key になるので path_pattern 由来が top prefix。
        # (これを含めないと空 origin route のオブジェクトがポリシー範囲外になり 403)。
        prefixes = []
        for r in self.routes:
            if r.is_lambda:
                continue
            prefix = r.origin_path or r.path_pattern.rstrip("/*")
            if prefix:
                prefixes.append(prefix)
        if self.managed_assets:
            prefixes.append("/pocket_managed")
        if not prefixes:
            return ""
        parts_list = [p.split("/") for p in prefixes]
        common: list[str] = []
        for segments in zip(*parts_list, strict=False):
            if len(set(segments)) == 1:
                common.append(segments[0])
            else:
                break
        return "/".join(common)

    @computed_field
    @property
    def default_route(self) -> RouteContext:
        for route in self.routes:
            if route.is_default:
                return route
        raise Exception("default route should be defined")

    def get_route(self, ref: str) -> RouteContext:
        for route in self.routes:
            if route.ref == ref:
                return route
        raise ValueError(f"route ref [{ref}] not found")

    @computed_field
    @property
    def uploadable_routes(self) -> list[RouteContext]:
        return [r for r in self.routes if r.upload_dir]

    @computed_field
    @property
    def extra_s3_routes(self) -> list[RouteContext]:
        return [
            route
            for route in self.routes
            if not route.is_default and not route.is_lambda
        ]

    @computed_field
    @property
    def extra_lambda_routes(self) -> list[RouteContext]:
        return [
            route for route in self.routes if route.is_lambda and not route.is_default
        ]

    @computed_field
    @property
    def has_lambda_route(self) -> bool:
        return any(route.is_lambda for route in self.routes)

    @computed_field
    @property
    def has_redirect_from(self) -> bool:
        return bool(self.redirect_from)

    @computed_field
    @property
    def managed_asset_files(self) -> list[str]:
        """managed_assets ディレクトリから配信するファイル名のリストを返す。

        managed_assets は pocket.toml のディレクトリからの相対パス。
        {managed_assets}/{stage}/ があればそれを使い、
        なければ {managed_assets}/default/ にフォールバックする。
        """
        if not self.managed_assets:
            return []
        # 相対パスは pocket.toml のディレクトリ基準 (CLI の upload と同じ)
        base = get_toml_path().resolve().parent / self.managed_assets
        stage_dir = base / self.stage
        if stage_dir.is_dir():
            asset_dir = stage_dir
        else:
            asset_dir = base / "default"
        if not asset_dir.is_dir():
            return []
        return [f.name for f in asset_dir.iterdir() if f.is_file()]

    @computed_field
    @cached_property
    def hosted_zone_id(self) -> str | None:
        return resolve_hosted_zone_id(self.domain, self.hosted_zone_id_override)

    @classmethod
    def from_settings(
        cls, cf: settings.CloudFront, root: settings.Settings, *, name: str
    ) -> CloudFrontContext:
        if not root.s3:
            raise RuntimeError("s3 is required when cloudfront is configured")
        resource_prefix = root.resource_prefix
        routes = [
            RouteContext.from_settings(r, cloudfront_name=name) for r in cf.routes
        ]
        deploy_hash = ""
        if any(r.is_deploy_hash for r in routes):
            deploy_hash = _get_deploy_hash()
        return cls(
            name=name,
            region=root.region,
            s3_region=root.region,
            stage=root.stage,
            domain=cf.domain,
            hosted_zone_id_override=cf.hosted_zone_id_override,
            slug=f"{root.slug}-{name}",
            bucket_name=root.s3.bucket_name(root.format_vars),
            resource_prefix=resource_prefix,
            redirect_from=[
                RedirectFromContext.from_settings(rf) for rf in cf.redirect_from
            ],
            routes=routes,
            deploy_hash=deploy_hash,
            signing_key=cf.signing_key,
            token_secret=cf.token_secret,
            basic_auth=cf.basic_auth,
            managed_assets=cf.managed_assets,
            waf=(
                CloudFrontWafContext(
                    enable_ip_set=cf.waf.enable_ip_set,
                    managed_rule_groups=cf.waf.managed_rule_groups,
                    allow_rules=[
                        CloudFrontWafAllowRuleContext(
                            path=rule.path, header=rule.header
                        )
                        for rule in cf.waf.allow_rules
                    ],
                    rate_limits=[
                        CloudFrontWafRateLimitContext(
                            limit=rule.limit,
                            window_sec=rule.window_sec,
                            action=rule.action,
                            path=rule.path,
                        )
                        for rule in cf.waf.rate_limits
                    ],
                )
                if cf.waf is not None
                else None
            ),
            enable_origin_verify=any(r.is_lambda for r in routes),
        )


def _get_deploy_hash() -> str:
    """git の short hash を取得する。DEPLOY_HASH 環境変数があればそちらを優先。

    Lambda runtime (Context を toml から再構築する経路) では git を呼ばない。
    deploy 時に env として注入済みなので通常は env で解決する。
    """
    import subprocess

    env_hash = os.environ.get("DEPLOY_HASH")
    if env_hash:
        return env_hash
    if is_runtime():
        return "unknown"
    try:
        result = subprocess.run(
            ["git", "rev-parse", "--short", "HEAD"],  # noqa: S607 git は PATH 前提の標準ツール
            capture_output=True,
            text=True,
        )
    except FileNotFoundError:
        return "unknown"
    if result.returncode == 0:
        return result.stdout.strip()
    return "unknown"


def deploy_hash_report(context: Context) -> str | None:
    """deploy 時に表示する DEPLOY_HASH の解決結果メッセージ (無関係なら None)。

    DEPLOY_HASH は全 container の env に注入されるため、container か deploy_hash
    route のどちらかがあれば「実際に使う値」と「出所 (DEPLOY_HASH env / git HEAD)」を
    明示する。どちらも無い構成 (S3 + CloudFront のみ等) では None。DEPLOY_HASH env
    の伝播漏れで黙って git short hash に落ち、版や CloudFront cache の分離が効かない
    footgun を deploy 時に可視化するのが狙い。出所判定は `_get_deploy_hash()` の
    優先順位 (env 優先) を鏡写しにする。
    """
    hashes = [cf.deploy_hash for cf in context.cloudfront.values() if cf.deploy_hash]
    if not hashes:
        hashes = [
            c.envs["DEPLOY_HASH"]
            for c in context.container.values()
            if c.envs.get("DEPLOY_HASH")
        ]
    if not hashes:
        return None
    value = hashes[0]
    if os.environ.get("DEPLOY_HASH"):
        return f"DEPLOY_HASH = {value} (DEPLOY_HASH env より)"
    if value == "unknown":
        return "DEPLOY_HASH = unknown (git HEAD 取得失敗 かつ DEPLOY_HASH env 未設定)"
    return (
        f"DEPLOY_HASH = {value} (git HEAD より; DEPLOY_HASH env は未設定 — "
        "連続 deploy で版 / CloudFront cache を分けたい場合は "
        "DEPLOY_HASH を明示してください)"
    )


def get_commit_hash() -> str:
    """git のフル commit hash を取得する。COMMIT_HASH 環境変数があればそちらを優先。

    build once 用のイメージタグに使う (CI では github.sha 等を COMMIT_HASH で渡せる)。
    deploy_hash (short hash) と違い、取得失敗時は黙って "unknown" にせず例外で落とす
    (誤ったタグで build/push してしまうのを防ぐため)。
    """
    import subprocess

    env_hash = os.environ.get("COMMIT_HASH")
    if env_hash:
        return env_hash
    result = subprocess.run(
        ["git", "rev-parse", "HEAD"],  # noqa: S607 git は PATH 前提の標準ツール
        capture_output=True,
        text=True,
    )
    if result.returncode != 0:
        raise RuntimeError(
            "git commit hash の取得に失敗しました (git リポジトリ外?)。"
            " COMMIT_HASH 環境変数で明示指定もできます。"
        )
    return result.stdout.strip()


def is_working_tree_dirty() -> bool:
    """git working tree に未コミットの変更があるか。

    build once では commit hash = image 内容 の同一性が前提なので、dirty な
    tree からの build を検知するために使う。git リポジトリ外など判定不能な
    場合は False (dirty 扱いしない。hash 取得側のエラーに任せる)。
    """
    import subprocess

    result = subprocess.run(
        ["git", "status", "--porcelain"],  # noqa: S607 git は PATH 前提の標準ツール
        capture_output=True,
        text=True,
    )
    if result.returncode != 0:
        return False
    return bool(result.stdout.strip())


def _build_service_contexts(s: settings.Settings) -> dict:
    """外部サービスのコンテキストを構築する"""
    ctx: dict = {}
    ctx["neon"] = NeonContext.from_settings(s.neon, s) if s.neon else None
    ctx["tidb"] = TiDbContext() if s.tidb else None
    ctx["dsql"] = DsqlContext.from_settings(s.dsql, s) if s.dsql else None
    ctx["rds"] = RdsContext.from_settings(s.rds, s) if s.rds else None
    ctx["ses"] = SesContext.from_settings(s.ses, s) if s.ses else None
    ctx["s3"] = S3Context.from_settings(s.s3, s) if s.s3 else None
    # 対象 DB (dsql / managed rds) がある stage だけ構築する。[backup] 未宣言でも
    # 構築する (destroy が plan の掃除と recovery point 残存の案内を担うため)
    has_backup_target = bool(s.dsql or (s.rds and s.rds.managed))
    ctx["backup"] = (
        BackupContext.from_settings(s.backup, s) if has_backup_target else None
    )
    return ctx


class Context(BaseModel):
    general: GeneralContext | None = None
    container: dict[str, ContainerContext] = {}
    # shared store (project 共有パス) の union view。shared 宣言 + 自動注入 +
    # user secret を持つ。container store は container[<name>].secrets が正
    secrets: SecretsContext | None = None
    neon: NeonContext | None = None
    tidb: TiDbContext | None = None
    dsql: DsqlContext | None = None
    rds: RdsContext | None = None
    backup: BackupContext | None = None
    ses: SesContext | None = None
    inbound: dict[str, InboundContext] = {}
    # 受信ドメイン → identity / DKIM / MX を持つ stack (inbound.*.domain から導出)
    inbound_domain: dict[str, InboundDomainContext] = {}
    s3: S3Context | None = None
    cloudfront: dict[str, CloudFrontContext] = {}
    # container 名 → その container stack に配置する scheduler
    scheduler: dict[str, SchedulerContext] = {}
    # [iam] external_roles。pocket は IAM role を作らず既存 role を参照する
    external_roles: bool = False
    # external_roles の role 名の prefix ({stage}-{project}-{iam.namespace}-)
    external_role_prefix: str = ""
    project_name: str
    stage: str

    def managed_secret_view(self, key: str) -> SecretsContext | None:
        """managed secret key の値が保存されている store view を解決する。

        shared 宣言 + 自動注入は shared store (Context.secrets)、それ以外は
        宣言している container の container store。cloudfront 系 resource が
        token_secret / basic_auth / signing_key の実値を読むときに使う。
        """
        if self.secrets and key in self.secrets.managed:
            return self.secrets
        for c_name in sorted(self.container):
            sc = self.container[c_name].secrets
            if sc and key in sc.managed:
                return sc
        return None

    def all_secrets_views(self) -> list[SecretsContext]:
        """全 store view (shared union + 各 container store)。mediator が使う。"""
        views: list[SecretsContext] = []
        if self.secrets:
            views.append(self.secrets)
        for c_name in sorted(self.container):
            sc = self.container[c_name].secrets
            if sc:
                views.append(sc)
        return views

    @staticmethod
    def _build_api_origins(
        slug: str,
        containers: dict[str, ContainerContext],
        cloudfront_ctx: dict[str, CloudFrontContext],
    ) -> None:
        """API route の handler 参照 → CFn Export名 のマッピングを構築する。

        route.handler は "<container>.<handler>" のドット記法。Export 名は
        {slug}-{container}-{handler}-api-domain。API がある間は route 参照に
        関係なく Export を維持し、最後の route 削除時の更新順序競合を防ぐ。
        """
        for c_name, container_ctx in containers.items():
            for h_key, handler_ctx in container_ctx.handlers.items():
                if handler_ctx.apigateway and not handler_ctx.export_api_domain:
                    container_ctx.handlers[h_key] = handler_ctx.model_copy(
                        update={
                            "export_api_domain": f"{slug}-{c_name}-{h_key}-api-domain"
                        }
                    )

        for cf_name, cf_ctx in cloudfront_ctx.items():
            api_origins: dict[str, str] = {}
            for route in cf_ctx.routes:
                if not (route.is_lambda and route.handler):
                    continue
                c_name, h_key = settings.parse_handler_ref(route.handler)
                export_name = f"{slug}-{c_name}-{h_key}-api-domain"
                api_origins[route.handler] = export_name
            if api_origins:
                cloudfront_ctx[cf_name] = cf_ctx.model_copy(
                    update={"api_origins": api_origins}
                )

    @classmethod
    def _apply_cloudfront_cross_refs(
        cls,
        s: settings.Settings,
        containers: dict[str, ContainerContext],
        cloudfront_ctx: dict[str, CloudFrontContext],
    ) -> dict[str, ContainerContext]:
        """CloudFront ↔ Container のクロススタック参照を構築する"""
        cls._build_api_origins(s.slug, containers, cloudfront_ctx)

        # signing_key_imports: CloudFrontKeys の Export を、その signing key
        # secret を宣言している container の Lambda 環境変数に注入する
        signing_imports: list[tuple[str, str, str]] = []  # (secret_key, env, export)
        for _cf_name, cf_ctx in cloudfront_ctx.items():
            if not cf_ctx.signing_key:
                continue
            spec = s.find_managed_secret(cf_ctx.signing_key)
            if spec is None:
                continue
            id_suffix = spec.options.get("id_environ_suffix", "_ID")
            signing_imports.append(
                (
                    cf_ctx.signing_key,
                    cf_ctx.signing_key + str(id_suffix),
                    f"{cf_ctx.slug}-public-key-id",
                )
            )
        if signing_imports:
            for name, c in s.container.items():
                declared = set(c.secrets.managed) if c.secrets else set()
                imports = {
                    env: exp
                    for secret_key, env, exp in signing_imports
                    if secret_key in declared
                }
                if imports:
                    containers[name] = containers[name].model_copy(
                        update={"signing_key_imports": imports}
                    )

        return containers

    @staticmethod
    def _inject_deploy_hash(
        containers: dict[str, ContainerContext],
        cloudfront_ctx: dict[str, CloudFrontContext],
    ) -> dict[str, ContainerContext]:
        """DEPLOY_HASH を全 container の envs に注入する (route の有無に依らず)。

        version 表示 / Sentry release / ログの版識別は CloudFront route と無関係な
        用途なので、deploy_hash route の有無で注入が切り替わると、route を撤去した
        側が気付かないまま他 container の版識別が消える (KN1450)。deploy_hash
        route があればその値 (同じ `_get_deploy_hash()` 由来) と揃える。利用者が
        envs に DEPLOY_HASH を明示している場合はそちらを優先する。
        """
        deploy_hashes = [
            cf_ctx.deploy_hash
            for cf_ctx in cloudfront_ctx.values()
            if cf_ctx.deploy_hash
        ]
        deploy_hash = deploy_hashes[0] if deploy_hashes else _get_deploy_hash()
        for name, container_ctx in containers.items():
            envs = dict(container_ctx.envs)
            envs.setdefault("DEPLOY_HASH", deploy_hash)
            containers[name] = containers[name].model_copy(update={"envs": envs})
        return containers

    @staticmethod
    def _connect_inbound(s: settings.Settings, containers: dict[str, ContainerContext]):
        inbound = {
            name: InboundContext.from_settings(name, s) for name in sorted(s.inbound)
        }
        for name, inlet in inbound.items():
            container, handler = settings.parse_handler_ref(inlet.config.handler)
            target = containers[container]
            if not target.permissions_boundary:
                target.permissions_boundary = os.environ.get(
                    "FORGE_PERMISSIONS_BOUNDARY_ARN"
                )
            target.inbound[name] = inlet
            sqs = target.handlers[handler].sqs
            if sqs is not None:
                sqs.message_retention_period = 1209600
                sqs.dead_letter_message_retention_period = 1209600
                sqs.retain = True

        return inbound

    @classmethod
    def from_settings(cls, s: settings.Settings) -> Context:
        general_ctx = GeneralContext.from_general_settings(s.general)
        svc = _build_service_contexts(s)

        containers: dict[str, ContainerContext] = {}
        for name, c in s.container.items():
            containers[name] = ContainerContext.from_settings(name, c, s)

        inbound = cls._connect_inbound(s, containers)

        cloudfront_ctx: dict[str, CloudFrontContext] = {}
        for name, cf in s.cloudfront.items():
            cloudfront_ctx[name] = CloudFrontContext.from_settings(cf, s, name=name)

        if containers:
            containers = cls._apply_cloudfront_cross_refs(s, containers, cloudfront_ctx)
            containers = cls._inject_deploy_hash(containers, cloudfront_ctx)

        scheduler_ctx: dict[str, SchedulerContext] = {}
        if s.scheduler and s.scheduler.schedules:
            if not containers:
                raise RuntimeError(
                    "scheduler requires container (validated in settings)"
                )
            for name, container_ctx in containers.items():
                sc = SchedulerContext.from_settings(
                    s.scheduler,
                    root=s,
                    container_name=name,
                    container_ctx=container_ctx,
                )
                if sc.has_schedules:
                    scheduler_ctx[name] = sc

        return cls(
            general=general_ctx,
            container=containers,
            secrets=_project_secrets_context(s),
            cloudfront=cloudfront_ctx,
            scheduler=scheduler_ctx,
            inbound=inbound,
            inbound_domain=InboundDomainContext.from_settings(s),
            external_roles=s.iam.external_roles,
            external_role_prefix=s.external_role_prefix,
            project_name=s.project_name,
            stage=s.stage,
            **svc,
        )

    @classmethod
    def from_toml(cls, *, stage: str):
        return cls.from_settings(settings.Settings.from_toml(stage=stage))

    @model_validator(mode="after")
    def check_django(self):
        for container_ctx in self.container.values():
            if not container_ctx.django:
                continue
            for key, storage in container_ctx.django.storages.items():
                if storage.store == "s3" and not self.s3:
                    raise ValueError("s3 is required for s3 storage")
                if storage.distribution and storage.distribution not in self.cloudfront:
                    raise ValueError(
                        f"storage '{key}': distribution '{storage.distribution}' "
                        f"not found in cloudfront"
                    )
            for _, cache in container_ctx.django.caches.items():
                if cache.store == "efs" and not (
                    container_ctx.vpc and container_ctx.vpc.efs
                ):
                    raise ValueError("vpc is required for efs cache")
        return self
