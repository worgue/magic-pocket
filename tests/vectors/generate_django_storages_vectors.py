"""django の storage の解決の共有 test vector を生成する (`just vectors`)。

`pocket django deploystatic` / `storage upload` は upload 先 (BACKEND・bucket_name・
location) を CLI (Rust) で計算する。runtime の
`pocket.django.utils.get_storages(stage=…)` の結果から同じ 3 つを取り出し、
`tests/data/django_storages/vectors.json` に書く。
Rust 側 (`crates/pocket-cli/src/django/deploy.rs` のテスト) は同じ入力を読んで、この値と
一致することを確かめる。

stage が `null` の vector は stage 無し
(`get_storages()` = general の django_fallback)。
読み込みの隔離と外部入力の fake は settings の vector と同じもの
(`generate_settings_vectors.py`) を使い、Python が引いた値を `external` に同梱する。
managed secret は未作成にする。

`--check` は書かずに、commit 済みの vector と一致するかを見る。
"""

from __future__ import annotations

import json

import click
from generate_settings_vectors import (
    REPO_ROOT,
    _place_managed_assets,
    fake_external,
    isolated_load,
)

from pocket.django.utils import get_storages
from pocket.runtime import get_context
from pocket.utils import tomllib

OUT_PATH = REPO_ROOT / "tests/data/django_storages/vectors.json"
CONTEXT: dict = {"project_name_fallback": "storages-prj", "env": {}}

# (入力の toml, stage)。stage の None は stage 無し
CASES: tuple[tuple[str, str | None], ...] = (
    ("tests/data/toml_vectors/context_full.toml", "dev"),
    ("tests/data/toml_vectors/context_full.toml", "live"),
    ("tests/data/toml/django_deploy_hash.toml", "dev"),
    ("tests/data/toml/cloudfront_object_hash.toml", "dev"),
    ("tests/data/toml/staticfiles_link.toml", "dev"),
    ("tests/data/toml/staticfiles_publish_command.toml", "dev"),
    ("tests/data/toml/staticfiles_publish_command.toml", None),
    # storage の options による上書き (runtime は OPTIONS に merge する)
    ("tests/data/django_storages/options.toml", "dev"),
    ("tests/data/django_storages/options.toml", None),
    # distribution の route (versioning 無し・manifest) と、route を省いた storage
    ("tests/data/django_storages/distribution.toml", "dev"),
)


def picked_storages(stage: str | None) -> dict:
    """get_storages の結果のうち、CLI が計算する BACKEND・bucket_name・location"""
    out = {}
    for key, value in get_storages(stage=stage).items():
        item = {"BACKEND": value["BACKEND"]}
        options = value.get("OPTIONS") or {}
        picked = {k: options[k] for k in ("bucket_name", "location") if k in options}
        if picked:
            item["OPTIONS"] = picked
        out[key] = item
    return out


def build_vector(toml: str, stage: str | None) -> dict:
    toml_path = REPO_ROOT / toml
    data = tomllib.loads(toml_path.read_text(encoding="utf-8"))
    with isolated_load(toml_path, CONTEXT):
        dir_files = _place_managed_assets(data)
        with fake_external(secret_ready=False) as external:
            get_context.cache_clear()
            storages = picked_storages(stage)
            get_context.cache_clear()
    return {
        "input": toml,
        "stage": stage,
        "context": CONTEXT,
        "external": {**external, "dir_files": dir_files},
        "storages": storages,
    }


def render() -> str:
    vectors = [build_vector(toml, stage) for toml, stage in CASES]
    return json.dumps(vectors, sort_keys=True, ensure_ascii=False, indent=2) + "\n"


@click.command()
@click.option("--check", is_flag=True, help="書かずに commit 済みの vector と比べる")
def main(check: bool):
    text = render()
    if check:
        if not OUT_PATH.is_file() or OUT_PATH.read_text(encoding="utf-8") != text:
            raise click.ClickException(
                "django storages の vector が古いです (`just vectors` で再生成)"
            )
        return
    OUT_PATH.write_text(text, encoding="utf-8")
    click.echo("%d 件の vector を書きました" % len(CASES), err=True)


if __name__ == "__main__":
    main()
