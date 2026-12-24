"""0.29.0 multi-container ([container.<name>] dict 化) の挙動テスト。

- 旧 [awscontainer] の明示エラー (移行案内)
- container 名 / secrets 整合性の validator
- 命名の container slot 挿入 (function / ECR / Export / queue)
- handler 参照のドット記法 (cloudfront routes / scheduler)
- per-container SecretsContext と project union (Context.secrets)
- runtime の container 解決 (POCKET_CONTAINER / 単一 fallback)
"""

from __future__ import annotations

from unittest import mock

import pytest

from pocket import settings
from pocket.context import Context
from pocket.runtime import resolve_container_name

_WSGI_CMD = "pocket.django.lambda_handlers.wsgi_handler"


def _base_data() -> dict:
    return {
        "stage": "dev",
        "general": {
            "region": "ap-northeast-1",
            "project_name": "testprj",
            "stages": ["dev"],
        },
    }


def _two_container_data() -> dict:
    data = _base_data()
    data["s3"] = {}
    data["container"] = {
        "mydjango": {
            "dockerfile_path": "Dockerfile",
            "handlers": {
                "wsgi": {"command": _WSGI_CMD, "apigateway": {}},
            },
            "secrets": {
                "managed": {"SECRET_KEY": {"type": "password"}},
            },
        },
        "v2": {
            "dockerfile_path": "v2/Dockerfile",
            "handlers": {
                "wsgi": {"command": "admin-v2", "apigateway": {}},
                "worker": {
                    "command": "admin-v2",
                    "sqs": {"dead_letter_alert": {"enabled": False}},
                },
            },
        },
    }
    data["cloudfront"] = {
        "web": {
            "routes": [
                {"path_pattern": "/v2/*", "type": "lambda", "handler": "v2.wsgi"},
                {"type": "lambda", "handler": "mydjango.wsgi", "is_default": True},
            ],
        },
    }
    return data


def test_legacy_awscontainer_rejected_with_migration_guide():
    data = _base_data()
    data["awscontainer"] = {"dockerfile_path": "Dockerfile"}
    with pytest.raises(ValueError, match=r"\[container\.<name>\]"):
        settings.Settings.model_validate(data)


def test_container_name_charset_restricted():
    data = _base_data()
    data["container"] = {"my-django": {"dockerfile_path": "Dockerfile"}}
    with pytest.raises(ValueError, match="container 名"):
        settings.Settings.model_validate(data)


def test_secrets_store_must_match_across_containers():
    data = _base_data()
    data["container"] = {
        "a": {"dockerfile_path": "Dockerfile", "secrets": {"store": "sm"}},
        "b": {"dockerfile_path": "Dockerfile", "secrets": {"store": "ssm"}},
    }
    with pytest.raises(ValueError, match="store は全 container で一致"):
        settings.Settings.model_validate(data)


def test_same_unshared_key_is_independent_per_container():
    """無印の同名宣言は container store が別れて独立した値になる (エラーにしない)。"""
    data = _base_data()
    data["container"] = {
        "a": {
            "dockerfile_path": "Dockerfile",
            "secrets": {"managed": {"API_TOKEN": {"type": "password"}}},
        },
        "b": {
            "dockerfile_path": "Dockerfile",
            "secrets": {
                # 独立した値なので spec が違ってもよい
                "managed": {
                    "API_TOKEN": {"type": "password", "options": {"length": 32}}
                }
            },
        },
    }
    context = Context.from_settings(settings.Settings.model_validate(data))
    sc_a = context.container["a"].secrets
    sc_b = context.container["b"].secrets
    assert sc_a is not None and sc_b is not None
    assert sc_a.pocket_key == "dev-testprj-a-pocket"
    assert sc_b.pocket_key == "dev-testprj-b-pocket"
    assert "API_TOKEN" in sc_a.managed and "API_TOKEN" in sc_b.managed
    # shared store には載らない
    assert context.secrets is not None
    assert context.secrets.managed == {}


def test_mixed_shared_flag_on_same_key_allowed():
    """同名 key の shared 有無の混在は許可 (shared 側が共有、無印側は独立)。

    「2 container で共有 + 1 container は独立」のようなユースケースがあるため
    エラーにしない。
    """
    data = _base_data()
    data["container"] = {
        "a": {
            "dockerfile_path": "Dockerfile",
            "secrets": {
                "managed": {"SECRET_KEY": {"type": "password", "shared": True}}
            },
        },
        "b": {
            "dockerfile_path": "Dockerfile",
            "secrets": {
                "managed": {"SECRET_KEY": {"type": "password", "shared": True}}
            },
        },
        "c": {
            "dockerfile_path": "Dockerfile",
            "secrets": {"managed": {"SECRET_KEY": {"type": "password"}}},
        },
    }
    context = Context.from_settings(settings.Settings.model_validate(data))
    # a / b は shared store で値を共有
    assert context.secrets is not None
    assert "SECRET_KEY" in context.secrets.managed
    for name in ("a", "b"):
        assert context.container[name].secrets is None
        shared_view = context.container[name].shared_secrets
        assert shared_view is not None and "SECRET_KEY" in shared_view.managed
    # c は container store に独立した値
    sc_c = context.container["c"].secrets
    assert sc_c is not None
    assert sc_c.pocket_key == "dev-testprj-c-pocket"
    assert "SECRET_KEY" in sc_c.managed


def test_cloudfront_referenced_secret_must_be_unambiguous():
    """cloudfront が名前参照する secret は無印の同名複数宣言だと曖昧なのでエラー。"""
    data = _two_container_data()
    data["container"]["mydjango"]["secrets"]["managed"]["BA"] = {
        "type": "basic_auth_credential",
        "options": {"username": "u"},
    }
    data["container"]["v2"]["secrets"] = {
        "managed": {
            "BA": {"type": "basic_auth_credential", "options": {"username": "u"}}
        }
    }
    data["s3"] = {}
    data["cloudfront"]["web"]["basic_auth"] = "BA"
    with pytest.raises(ValueError, match="曖昧"):
        settings.Settings.model_validate(data)

    # shared と無印の混在参照も候補が 2 つになるため曖昧
    data["container"]["mydjango"]["secrets"]["managed"]["BA"]["shared"] = True
    with pytest.raises(ValueError, match="曖昧"):
        settings.Settings.model_validate(data)

    # 全宣言 shared なら値が 1 つに決まるので OK
    data["container"]["v2"]["secrets"]["managed"]["BA"]["shared"] = True
    settings.Settings.model_validate(data)


def test_shared_key_with_different_spec_rejected():
    data = _base_data()
    data["container"] = {
        "a": {
            "dockerfile_path": "Dockerfile",
            "secrets": {
                "managed": {"SECRET_KEY": {"type": "password", "shared": True}}
            },
        },
        "b": {
            "dockerfile_path": "Dockerfile",
            "secrets": {
                "managed": {
                    "SECRET_KEY": {
                        "type": "password",
                        "options": {"length": 32},
                        "shared": True,
                    }
                }
            },
        },
    }
    with pytest.raises(ValueError, match="異なる spec"):
        settings.Settings.model_validate(data)


def test_shared_key_lives_in_project_store():
    """shared = true の同名宣言は shared store (project パス) で値を共有する。"""
    data = _base_data()
    data["container"] = {
        "a": {
            "dockerfile_path": "Dockerfile",
            "secrets": {
                "managed": {"SECRET_KEY": {"type": "password", "shared": True}}
            },
        },
        "b": {
            "dockerfile_path": "Dockerfile",
            "secrets": {
                "managed": {"SECRET_KEY": {"type": "password", "shared": True}}
            },
        },
    }
    context = Context.from_settings(settings.Settings.model_validate(data))
    assert context.secrets is not None
    assert set(context.secrets.managed) == {"SECRET_KEY"}
    assert context.secrets.pocket_key == "dev-testprj-pocket"
    # container store 側には入らない (shared 宣言のみの container は view 無し)
    assert context.container["a"].secrets is None
    assert context.container["b"].secrets is None
    # 両 container の env には shared store view 経由で載る
    for name in ("a", "b"):
        shared_view = context.container[name].shared_secrets
        assert shared_view is not None
        assert "SECRET_KEY" in shared_view.managed
        assert shared_view.pocket_key == "dev-testprj-pocket"


def test_route_handler_requires_dot_notation():
    data = _two_container_data()
    data["cloudfront"]["web"]["routes"][0]["handler"] = "wsgi"
    with pytest.raises(ValueError, match="ドット記法"):
        settings.Settings.model_validate(data)


def test_route_handler_unknown_container_rejected():
    data = _two_container_data()
    data["cloudfront"]["web"]["routes"][0]["handler"] = "ghost.wsgi"
    with pytest.raises(ValueError, match="container 'ghost'"):
        settings.Settings.model_validate(data)


def test_api_origins_use_container_qualified_export_names():
    context = Context.from_settings(
        settings.Settings.model_validate(_two_container_data())
    )
    cf = context.cloudfront["web"]
    assert cf.api_origins == {
        "v2.wsgi": "dev-testprj-v2-wsgi-api-domain",
        "mydjango.wsgi": "dev-testprj-mydjango-wsgi-api-domain",
    }
    assert (
        context.container["v2"].handlers["wsgi"].export_api_domain
        == "dev-testprj-v2-wsgi-api-domain"
    )


def test_unshared_secret_lives_in_container_store():
    """shared でない managed 宣言は container store に入る。"""
    context = Context.from_settings(
        settings.Settings.model_validate(_two_container_data())
    )
    django_sc = context.container["mydjango"].secrets
    assert django_sc is not None
    assert set(django_sc.managed) == {"SECRET_KEY"}
    # container store のパスに container 名が入る (SM コンソールでの識別性)
    assert django_sc.pocket_key == "dev-testprj-mydjango-pocket"
    # secrets 宣言の無い container には container store view が付かない
    assert context.container["v2"].secrets is None
    # shared store union に入る managed は、shared 宣言が無ければ自動注入の分だけ
    # (lambda route があるので origin verify の secret)
    assert context.secrets is not None
    assert set(context.secrets.managed) == {"POCKET_ORIGIN_VERIFY_SECRET"}
    assert context.secrets.pocket_key == "dev-testprj-pocket"


def test_scheduler_entries_split_per_container():
    data = _two_container_data()
    data["scheduler"] = {
        "schedules": {
            "cleanup": {
                "scheduler": "pocket.sqs_scheduler",
                "rate": "15 minutes",
                "handler": "v2.worker",
                "message": {"job": "cleanup"},
            },
        }
    }
    context = Context.from_settings(settings.Settings.model_validate(data))
    # entry は v2 側の stack にだけ配置される
    assert set(context.scheduler) == {"v2"}
    sc = context.scheduler["v2"]
    assert sc.role_name == "dev-testprj-pocket-v2-scheduler"
    # template 内の論理参照用に handler はローカル key になる
    assert sc.schedules[0].handler == "worker"
    [queue_arn] = sc.sqs_queue_arns
    assert queue_arn.endswith(":${AWS::AccountId}:dev-testprj-pocket-v2-worker")


def test_resolve_container_name_env_and_fallback(monkeypatch):
    context = Context.from_settings(
        settings.Settings.model_validate(_two_container_data())
    )
    monkeypatch.delenv("POCKET_CONTAINER", raising=False)
    with pytest.raises(RuntimeError, match="POCKET_CONTAINER"):
        resolve_container_name(context)
    monkeypatch.setenv("POCKET_CONTAINER", "v2")
    assert resolve_container_name(context) == "v2"
    with pytest.raises(RuntimeError, match="'ghost'"):
        resolve_container_name(context, "ghost")

    # 単一 container なら省略時にそれが選択される
    monkeypatch.delenv("POCKET_CONTAINER", raising=False)
    data = _two_container_data()
    del data["container"]["v2"]
    data["cloudfront"]["web"]["routes"] = [
        {"type": "lambda", "handler": "mydjango.wsgi", "is_default": True}
    ]
    single = Context.from_settings(settings.Settings.model_validate(data))
    assert resolve_container_name(single) == "mydjango"


class _FakeStore:
    def __init__(self, secrets: dict):
        self.secrets = dict(secrets)
        self.deleted: set[str] = set()

    def update_secrets(self, new_secrets: dict):
        self.secrets = dict(new_secrets)

    def delete_secret_keys(self, keys):
        self.deleted |= set(keys)
        for key in keys:
            self.secrets.pop(key, None)


def _user_secret_only_shared_data() -> dict:
    """managed は container store のみ、shared store は user secret だけ持つ構成。

    example-neon と同じ形 (`type =` の stored user secret + shared 宣言なし)。
    """
    data = _base_data()
    data["neon"] = {"project_name": "testprj"}
    data["container"] = {
        "main": {
            "dockerfile_path": "Dockerfile",
            "secrets": {
                "store": "ssm",
                "managed": {"SECRET_KEY": {"type": "password"}},
                "user": {"DATABASE_URL": {"type": "neon_database_url"}},
            },
        },
    }
    return data


def test_shared_view_without_managed_is_not_granted_nor_read():
    """managed が空の shared view は IAM 許可も pocket_store 読み取りもしないこと

    0.29.0 の multi-container 化以降、user secret だけを持つ container では
    shared view が「managed 空 + user あり」で生成される。IAM 側は
    `self.managed` が空だと store パスを許可しないのに、runtime は
    pocket_store を無条件に読んでいたため、GetParametersByPath が
    AccessDenied になり Lambda が INIT で全滅していた。
    """
    from pocket import runtime as pocket_runtime

    context = Context.from_settings(
        settings.Settings.model_validate(_user_secret_only_shared_data())
    )
    own = context.container["main"]
    shared_view = own.shared_secrets
    # user secret があるため shared view 自体は生成されるが managed は空
    assert shared_view is not None
    assert shared_view.managed == {}
    # IAM: shared store のパス (/{pocket_key}/*) は許可されない
    shared_path_arn = (
        "arn:aws:ssm:${AWS::Region}:${AWS::AccountId}:parameter/"
        + shared_view.pocket_key
        + "/*"
    )
    assert shared_path_arn not in own.allowed_ssm_resources

    # runtime: 許可されていない shared store を読みに行かないこと
    container_sc = own.secrets
    assert container_sc is not None
    object.__setattr__(container_sc, "pocket_store", _FakeStore({"SECRET_KEY": "v"}))

    class _ExplodingStore(_FakeStore):
        @property
        def secrets(self):  # type: ignore[override]
            raise AssertionError("許可の無い shared store を読んではいけない")

        @secrets.setter
        def secrets(self, value):
            pass

    object.__setattr__(shared_view, "pocket_store", _ExplodingStore({}))

    class _FakeUserStore:
        def read(self, spec, required=True):
            return "postgres://example/db"

    for sc in own.secrets_views():
        object.__setattr__(sc, "user_store", _FakeUserStore())

    with mock.patch.object(pocket_runtime, "get_context", return_value=context):
        with mock.patch.object(pocket_runtime, "get_own_container", return_value=own):
            secrets = pocket_runtime.get_secrets(stage="dev")

    assert secrets["SECRET_KEY"] == "v"
    assert secrets["DATABASE_URL"] == "postgres://example/db"


def test_multi_container_naming():
    """命名表どおりに container slot が挿入されること。"""
    context = Context.from_settings(
        settings.Settings.model_validate(_two_container_data())
    )
    django = context.container["mydjango"]
    v2 = context.container["v2"]
    assert django.handlers["wsgi"].function_name == "dev-testprj-pocket-mydjango-wsgi"
    assert v2.handlers["wsgi"].function_name == "dev-testprj-pocket-v2-wsgi"
    assert v2.handlers["worker"].sqs is not None
    assert v2.handlers["worker"].sqs.name == "dev-testprj-pocket-v2-worker"
    assert django.ecr_name == "dev-testprj-pocket-mydjango-lambda"
    assert v2.ecr_name == "dev-testprj-pocket-v2-lambda"


def test_origin_verify_secret_only_on_lambda_route_containers():
    """origin verify の secret は、lambda route に載った container だけに入る。

    載っていない container の env に入ると、そこに入れた OriginVerifyMiddleware が
    直接の request (その container は API を直接公開している) を拒否し始める。
    """
    data = _two_container_data()
    data["cloudfront"]["web"]["routes"] = [
        {"type": "lambda", "handler": "mydjango.wsgi", "is_default": True},
    ]
    context = Context.from_settings(settings.Settings.model_validate(data))
    on_route = context.container["mydjango"].shared_secrets
    assert on_route is not None
    assert "POCKET_ORIGIN_VERIFY_SECRET" in on_route.managed
    off_route = context.container["v2"].shared_secrets
    assert off_route is None or "POCKET_ORIGIN_VERIFY_SECRET" not in off_route.managed
    # store に作る側 (project 全体の view) には載る
    assert context.secrets is not None
    assert "POCKET_ORIGIN_VERIFY_SECRET" in context.secrets.managed
    # authorizer も付かない
    assert context.container["v2"].use_origin_verify is False
    assert context.container["mydjango"].use_origin_verify is True


def _dedicated_data(*, shared_web: bool) -> dict:
    """v2 だけを指す専用の cloudfront を足す (shared_web = web は mydjango を指す)。"""
    data = _two_container_data()
    web_routes = [{"is_default": True, "origin_path": "/spa"}]
    if shared_web:
        web_routes = [
            {"type": "lambda", "handler": "mydjango.wsgi", "is_default": True}
        ]
    data["cloudfront"] = {
        "web": {"routes": web_routes},
        "mcp": {
            "dedicated_origin_verify_secret": True,
            "routes": [{"type": "lambda", "handler": "v2.wsgi", "is_default": True}],
        },
    }
    return data


def test_dedicated_origin_verify_moves_secret_to_container_store():
    """専用の宣言をした側だけ、origin verify の secret が container store へ移る。"""
    key = "POCKET_ORIGIN_VERIFY_SECRET"
    context = Context.from_settings(
        settings.Settings.model_validate(_dedicated_data(shared_web=True))
    )
    v2 = context.container["v2"]
    assert v2.dedicated_origin_verify is True
    assert v2.secrets is not None
    assert v2.secrets.pocket_key == "dev-testprj-v2-pocket"
    assert v2.secrets.managed[key].type == "origin_verify_secret"
    assert v2.shared_secrets is None or key not in v2.shared_secrets.managed
    django = context.container["mydjango"]
    assert django.dedicated_origin_verify is False
    assert django.secrets is None or key not in django.secrets.managed
    assert django.shared_secrets is not None
    assert key in django.shared_secrets.managed
    assert context.secrets is not None
    assert key in context.secrets.managed


def test_dedicated_origin_verify_keeps_empty_project_view():
    """専用の宣言だけでも project 共有の view は残る (前の共有の値を掃除できる)。"""
    data = _dedicated_data(shared_web=False)
    for container in data["container"].values():
        container.pop("secrets", None)
    context = Context.from_settings(settings.Settings.model_validate(data))
    assert context.secrets is not None
    assert context.secrets.pocket_key == "dev-testprj-pocket"
    assert context.secrets.managed == {}
    # 宣言が無ければ、今までどおり view を作らない
    data["cloudfront"].pop("mcp")
    context = Context.from_settings(settings.Settings.model_validate(data))
    assert context.secrets is None


def test_dedicated_origin_verify_value_wins_over_shared_store():
    """両方の store に値があっても、専用の container の env には専用の値が入る。"""
    from pocket import runtime as pocket_runtime

    key = "POCKET_ORIGIN_VERIFY_SECRET"
    data = _dedicated_data(shared_web=True)
    # v2 にも共有の store を読ませる
    secrets = data["container"]["v2"].setdefault("secrets", {})
    secrets.setdefault("managed", {})["SHARED_KEY"] = {
        "type": "password",
        "shared": True,
    }
    context = Context.from_settings(settings.Settings.model_validate(data))
    own = context.container["v2"]
    assert own.secrets is not None
    assert own.shared_secrets is not None
    object.__setattr__(own.secrets, "pocket_store", _FakeStore({key: "dedicated"}))
    object.__setattr__(
        own.shared_secrets,
        "pocket_store",
        _FakeStore({key: "shared", "SHARED_KEY": "s"}),
    )
    with mock.patch.object(pocket_runtime, "get_context", return_value=context):
        with mock.patch.object(pocket_runtime, "get_own_container", return_value=own):
            envs = pocket_runtime.get_secrets(stage="dev")
    assert envs[key] == "dedicated"
    assert envs["SHARED_KEY"] == "s"
