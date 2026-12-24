from __future__ import annotations

import os
from functools import cache
from typing import TYPE_CHECKING

import boto3
from botocore.exceptions import ClientError

from pocket.general_context import GeneralContext

from .context import Context
from .settings import ManagedSecretSpec
from .utils import echo, get_stage

if TYPE_CHECKING:
    from .context import ContainerContext


@cache
def get_context(stage: str) -> Context:
    return Context.from_toml(stage=stage)


def resolve_container_name(context: Context, container: str | None = None) -> str:
    """操作対象の container 名を解決する。

    優先順: 明示引数 > POCKET_CONTAINER 環境変数 (CFn が各 function に注入) >
    container が 1 つだけならそれ。複数 container で特定できない場合はエラー
    (silent に誤った container を選ばない)。
    """
    name = container or os.environ.get("POCKET_CONTAINER")
    if name:
        if name not in context.container:
            raise RuntimeError(
                "container '%s' は設定にありません。定義済み: %s"
                % (name, ", ".join(sorted(context.container)))
            )
        return name
    if len(context.container) == 1:
        return next(iter(context.container))
    raise RuntimeError(
        "複数の container が定義されています (%s)。POCKET_CONTAINER 環境変数か"
        " --container で対象を指定してください。" % ", ".join(sorted(context.container))
    )


def get_own_container(context: Context, container: str | None = None):
    return context.container[resolve_container_name(context, container)]


def _pocket_secret_to_envs(
    key: str, secrets: str | dict[str, str], spec: ManagedSecretSpec
) -> dict[str, str]:
    if isinstance(secrets, str):
        return {key: secrets}
    elif spec.type == "rsa_pem_base64":
        # デフォルトは settings.ManagedSecretSpec のコメントおよび Rust 実装
        # (crates/pocket-rs/src/secrets/mod.rs) と揃える
        pem_suffix = spec.options.get("pem_base64_environ_suffix", "_PEM_BASE64")
        pub_suffix = spec.options.get("pub_base64_environ_suffix", "_PUB_BASE64")
        return {
            f"{key}{pem_suffix}": secrets["pem"],
            f"{key}{pub_suffix}": secrets["pub"],
        }
    elif spec.type == "cloudfront_signing_key":
        pem_suffix = spec.options.get("pem_base64_environ_suffix", "_PEM_BASE64")
        pub_suffix = spec.options.get("pub_base64_environ_suffix", "_PUB_BASE64")
        # key_id は CFn ImportValue で Lambda 環境変数に設定されるため不要
        return {
            f"{key}{pem_suffix}": secrets["pem"],
            f"{key}{pub_suffix}": secrets["pub"],
        }
    raise Exception(f"Unsupported pocket secret spec: {spec}")


def _tolerated_shared_keys(context: Context) -> set[str]:
    """shared store 上に存在してよい key の集合 (orphan 警告の基準)。

    shared store は project 共有のため、他 container の shared 宣言や、
    container store へ移行中の旧残骸 (shared でない宣言 key) も載っている。
    これらは orphan ではないので警告しない。
    """
    keys: set[str] = set()
    if context.secrets:
        keys |= set(context.secrets.managed)
    for c in context.container.values():
        if c.secrets:
            keys |= set(c.secrets.managed)
    return keys


def get_secrets(stage: str | None = None, *, container: str | None = None) -> dict:
    stage = stage or get_stage()
    if stage == "__none__":
        return {}
    context = get_context(stage=stage)
    if not context.container:
        return {}
    own = get_own_container(context, container)
    secrets = {}
    # managed: container store → shared store の順に pocket_store 経由で読む
    # (SM/SSM は store 実装が自動ディスパッチ)。shared store には他 container の
    # キーも載るため、自 view の managed に無いキーは黙ってスキップする
    tolerated = _tolerated_shared_keys(context)
    for sc in own.secrets_views():
        is_shared_store = sc is own.shared_secrets
        # managed が空の view は pocket_store を読まない。読んでも全キーが
        # 「自 view の managed に無い」で捨てられるだけな上、IAM 側の
        # allowed_ssm_resources / allowed_sm_resources は `self.managed` が
        # 空だと store パスを許可しないため、読みに行くと AccessDenied で
        # INIT が落ちる (user secret だけを持つ shared view で発生する)。
        for key, value in (sc.pocket_store.secrets if sc.managed else {}).items():
            if key not in sc.managed:
                if is_shared_store and key in tolerated:
                    continue
                # 文言はストア種別 (SM/SSM) 非依存にする
                echo.warning(
                    "store 上のキー '%s' が managed 定義にありません。"
                    " pocket deploy で同期してください。" % key
                )
                continue
            envs = _pocket_secret_to_envs(key, value, sc.managed[key])
            secrets.update(envs)
        # user: stored user secret store 経由で読む (CLI の store-url / verify と
        # 同一実装)。欠落 (NotFound) は required=True で ClientError のまま即失敗
        for key, spec in sc.user.items():
            secrets[key] = sc.user_store.read(spec, required=True)
    return secrets


def set_envs_from_secrets(stage: str | None = None):
    if os.environ.get("POCKET_ENVS_SECRETS_LOADED") == "true":
        return
    data = get_secrets(stage)
    for key, value in data.items():
        os.environ[key] = value
    _set_rds_database_url()
    _set_dsql_token()
    # 途中で例外が出た場合に再呼び出しで復旧できるよう、フラグは成功後に立てる
    os.environ["POCKET_ENVS_SECRETS_LOADED"] = "true"


def _read_rds_secret_string() -> str | None:
    """RDS 認証情報の JSON 文字列を store (sm / ssm) から取得する。

    POCKET_RDS_SECRET_STORE = "ssm" のときは POCKET_RDS_SSM_PARAM の SecureString を、
    それ以外は POCKET_RDS_SECRET_ARN の Secrets Manager secret を読む。どちらも未設定
    なら None (= RDS 以外)。
    """
    if os.environ.get("POCKET_RDS_SECRET_STORE") == "ssm":
        param_name = os.environ.get("POCKET_RDS_SSM_PARAM")
        if not param_name:
            return None
        ssm = boto3.client("ssm")
        res = ssm.get_parameter(Name=param_name, WithDecryption=True)
        return res["Parameter"]["Value"]
    rds_secret_arn = os.environ.get("POCKET_RDS_SECRET_ARN")
    if not rds_secret_arn:
        return None
    sm = boto3.client("secretsmanager")
    return sm.get_secret_value(SecretId=rds_secret_arn)["SecretString"]


def _set_rds_database_url():
    """RDS 認証情報 (sm / ssm) から DATABASE_URL を構築する。

    ManageMasterUserPassword のシークレットには host/port/dbname が
    含まれない場合があるため、Lambda 環境変数で補完する。
    """
    import json
    import urllib.parse

    secret_string = _read_rds_secret_string()
    if secret_string is None:
        return
    data = json.loads(secret_string)
    password = urllib.parse.quote(data["password"], safe="")
    username = data.get("username", "postgres")
    host = data.get("host") or os.environ.get("POCKET_RDS_ENDPOINT", "")
    port = data.get("port") or os.environ.get("POCKET_RDS_PORT", "5432")
    dbname = data.get("dbname") or os.environ.get("POCKET_RDS_DBNAME", "")
    os.environ["DATABASE_URL"] = (
        f"postgres://{username}:{password}@{host}:{port}/{dbname}"
    )


def _set_dsql_token() -> str | None:
    """POCKET_DSQL_ENDPOINT があれば IAM 認証トークンを生成し POCKET_DSQL_TOKEN に設定。

    `[container.<name>.iam] dsql = "connect"` の container (POCKET_DSQL_ACCESS =
    connect) では admin 以外の接続用のトークンを作る。
    DSQL 未設定 (endpoint/region が無い) 場合は None を返す。
    """
    dsql_endpoint = os.environ.get("POCKET_DSQL_ENDPOINT")
    dsql_region = os.environ.get("POCKET_DSQL_REGION")
    if not dsql_endpoint or not dsql_region:
        return None
    client = boto3.client("dsql", region_name=dsql_region)
    if os.environ.get("POCKET_DSQL_ACCESS") == "connect":
        token = client.generate_db_connect_auth_token(dsql_endpoint, dsql_region)
    else:
        token = client.generate_db_connect_admin_auth_token(dsql_endpoint, dsql_region)
    os.environ["POCKET_DSQL_TOKEN"] = token
    return token


def refresh_dsql_token() -> str | None:
    """DSQL の IAM 認証トークンを再生成し、POCKET_DSQL_TOKEN を最新化して返す。

    POCKET_DSQL_TOKEN は cold start で 1 回しか生成されず約 15 分で失効する。長時間
    稼働した warm Lambda が新しい接続を張る直前に本関数を呼ぶと、最新トークンで
    再接続でき、期限切れトークンによる認証失敗を避けられる。DSQL 未設定の場合は
    None を返す。
    """
    return _set_dsql_token()


# 後方互換エイリアス
get_secrets_from_secretsmanager = get_secrets
set_envs_from_secretsmanager = set_envs_from_secrets


def _get_host(c_context: ContainerContext, key: str) -> str | None:
    """CFN stack output と context data から host を取得"""
    handler = c_context.handlers[key]
    if handler.apigateway is None:
        return None
    if handler.apigateway.domain:
        return handler.apigateway.domain
    apiendpoint_key = key.capitalize() + "ApiEndpoint"
    stack_name = f"{c_context.slug}-container-{c_context.name}"
    cfn = boto3.client("cloudformation", region_name=c_context.region)
    try:
        res = cfn.describe_stacks(StackName=stack_name)
        outputs = res["Stacks"][0].get("Outputs", [])
        for output in outputs:
            if output["OutputKey"] == apiendpoint_key:
                return output["OutputValue"][len("https://") :]
    except cfn.exceptions.ClientError:
        pass
    return None


def _get_hosts(c_context: ContainerContext) -> dict[str, str | None]:
    """全 handler の hosts を取得"""
    data: dict[str, str | None] = {}
    for key, handler in c_context.handlers.items():
        if handler.apigateway is not None:
            data[key] = _get_host(c_context, key)
    return data


# sqs:GetQueueUrl が明示の Deny などで拒否されたときの error code (旧 query protocol と
# JSON protocol)。SQS の権限がまったく無い role には、SQS は QueueDoesNotExist を返す
_ACCESS_DENIED_CODES = ("AccessDenied", "AccessDeniedException")


def _get_queueurls(
    c_context: ContainerContext, *, is_own: bool
) -> dict[str, str | None]:
    """SQS get_queue_url で queue URL を取得

    queue が無いとき (SQS の権限が無い role では、あっても同じ応答になる) は、
    警告して続ける。拒否 (AccessDenied) は、他 container の queue なら同じく続け
    (container ごとに role を絞ると、使わない queue の権限が無いのは正常)、自
    container の queue なら設定の誤りなので、そのまま起動を止める。
    """
    data: dict[str, str | None] = {}
    # client は 1 つ作って使い回す (except 節での再生成はたまたま同一クラスに
    # 解決されているだけで壊れやすい)
    sqs = boto3.client("sqs")
    for key, handler in c_context.handlers.items():
        if handler.sqs:
            try:
                res = sqs.get_queue_url(QueueName=handler.sqs.name)
                data[key] = res["QueueUrl"]
            except ClientError as e:
                code = e.response.get("Error", {}).get("Code")
                missing = isinstance(e, sqs.exceptions.QueueDoesNotExist)
                denied = not is_own and code in _ACCESS_DENIED_CODES
                if not (missing or denied):
                    raise
                echo.warning(
                    "container '%s' の queue '%s' が無いか、URL を引く権限が"
                    "ありません (%s)。この queue の URL の環境変数は設定しません。"
                    % (c_context.name, handler.sqs.name, code)
                )
                data[key] = None
        else:
            data[key] = None
    return data


def _get_cloudfront_domains(context: Context) -> dict[str, str]:
    """CloudFront スタックの Output から distribution ドメインを取得"""
    domains: dict[str, str] = {}
    for name, cf_ctx in context.cloudfront.items():
        stack_name = f"{cf_ctx.slug}-cloudfront"
        cfn = boto3.client("cloudformation", region_name=cf_ctx.region)
        try:
            res = cfn.describe_stacks(StackName=stack_name)
            outputs = res["Stacks"][0].get("Outputs", [])
            for output in outputs:
                if output["OutputKey"] == "DistributionDomainName":
                    domains[name] = output["OutputValue"]
                    break
        except cfn.exceptions.ClientError:
            pass
    return domains


def _set_container_resource_envs(
    c_name: str, c_ctx: ContainerContext, *, is_own: bool
) -> list[str]:
    """container 1 つ分の host / queue URL env を設定し、host 一覧を返す。

    自 container の handler は従来どおり非修飾名 (POCKET_<HANDLER>_HOST 等) でも
    参照できる。他 container は POCKET_<CONTAINER>_<HANDLER>_HOST の修飾名のみ。
    """
    hosts = []
    for lambda_key, host in _get_hosts(c_ctx).items():
        if not host:
            continue
        hosts.append(host)
        qualified = "%s_%s" % (c_name.upper(), lambda_key.upper())
        os.environ["POCKET_%s_HOST" % qualified] = host
        os.environ["POCKET_%s_ENDPOINT" % qualified] = "https://%s" % host
        if is_own:
            os.environ["POCKET_%s_HOST" % lambda_key.upper()] = host
            os.environ["POCKET_%s_ENDPOINT" % lambda_key.upper()] = "https://%s" % host
    for lambda_key, queueurl in _get_queueurls(c_ctx, is_own=is_own).items():
        if not queueurl:
            continue
        qualified = "%s_%s" % (c_name.upper(), lambda_key.upper())
        os.environ["POCKET_%s_QUEUEURL" % qualified] = queueurl
        if is_own:
            os.environ["POCKET_%s_QUEUEURL" % lambda_key.upper()] = queueurl
    return hosts


def set_envs_from_aws_resources(
    stage: str | None = None,
):
    if os.environ.get("POCKET_ENVS_AWS_RESOURCES_LOADED") == "true":
        return
    general_context = GeneralContext.from_toml()
    os.environ["POCKET_PROJECT_NAME"] = general_context.project_name
    os.environ["POCKET_REGION"] = general_context.region
    stage = stage or get_stage()
    if stage == "__none__":
        os.environ["POCKET_ENVS_AWS_RESOURCES_LOADED"] = "true"
        return {}
    context = get_context(stage=stage)
    if context.container:
        own_name = resolve_container_name(context)
        hosts = []
        for c_name in sorted(context.container):
            hosts += _set_container_resource_envs(
                c_name, context.container[c_name], is_own=c_name == own_name
            )
        # カンマ区切り。django/runtime.py が ALLOWED_HOSTS へカンマ結合で append する
        os.environ["POCKET_HOSTS"] = ",".join(hosts)
    else:
        os.environ["POCKET_HOSTS"] = ""
    # CloudFront distribution ドメインを環境変数に設定
    if context.cloudfront:
        cf_domains = _get_cloudfront_domains(context)
        for name, domain in cf_domains.items():
            os.environ["POCKET_CLOUDFRONT_%s_DOMAIN" % name.upper()] = domain
    # 途中で例外が出た場合に再呼び出しで復旧できるよう、フラグは成功後に立てる
    os.environ["POCKET_ENVS_AWS_RESOURCES_LOADED"] = "true"
