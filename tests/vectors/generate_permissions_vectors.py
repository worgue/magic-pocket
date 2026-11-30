"""`pocket permissions` の出力の共有 test vector を生成する (`just vectors`)。

settings の vector と同じ入力 (toml × その stages) について、`pocket permissions list`
(text / json)・`role-names`・`roles` の stdout を
`tests/data/permissions_vectors/<group>/<名前>.<stage>.json` に書く。CLI
(`pocket permissions`) は同じ入力から同じ文字列を出すことを確かめる
(`crates/pocket-cli/src/permissions.rs` のテスト)。

- `groups` (付与した action group の名前)・`list_text`・`list_json`・`role_names` は
  runtime の `pocket.permissions` から作る。group の網羅の検査は
  `tests/test_permissions_vectors.py`
- `roles` は固定の期待値。生成器は commit 済みの値をそのまま残し、新しい入力には空文字
  (Context を組めない入力には null) を置く。値は
  `POCKET_UPDATE_VECTORS=1 cargo test` (`just vectors` が続けて実行する) が書く
- Context の外部入力は settings の vector と同じ fake で、SM の managed secret は
  全 stage で「作成済み」にする。使った値を `external` に同梱する

`--check` は書かずに、commit 済みの vector と一致するか (不足・余分を含む) を見る。
"""

from __future__ import annotations

import json
from pathlib import Path

import click
from generate_settings_vectors import (
    REPO_ROOT,
    _place_managed_assets,
    fake_external,
    input_context,
    isolated_load,
    iter_inputs,
)
from pydantic import ValidationError

from pocket.context import Context
from pocket.permissions import _enabled_groups, compute_actions, external_role_names
from pocket.settings import Settings
from pocket.utils import tomllib

OUT_DIR = REPO_ROOT / "tests/data/permissions_vectors"
FAKE_ACCOUNT = "123456789012"


def _roles(settings: Settings, path: Path) -> str | None:
    """`roles` の値 (commit 済みの固定値。新しい入力は空文字、組めない入力は None)"""
    try:
        # 外部入力 (secret の ARN) を fake に引かせ、`external` に記録する
        Context.from_settings(settings).model_dump(mode="json")
    except (ValueError, RuntimeError, ValidationError):
        return None
    if path.is_file():
        return json.loads(path.read_text(encoding="utf-8"))["roles"]
    return ""


def build_vector(toml_path: Path, stage: str, context: dict, path: Path) -> dict:
    data = tomllib.loads(toml_path.read_text(encoding="utf-8"))
    with isolated_load(toml_path, context):
        settings = Settings.from_toml(stage=stage)
        dir_files = _place_managed_assets(data)
        with fake_external(True) as external:
            roles = _roles(settings, path)
        external = {**external, "dir_files": dir_files}
    actions = compute_actions(settings)
    return {
        "input": toml_path.relative_to(REPO_ROOT).as_posix(),
        "stage": stage,
        "context": context,
        "external": external,
        "account_id": FAKE_ACCOUNT,
        "groups": _enabled_groups(settings),
        "list_text": "".join(action + "\n" for action in actions),
        "list_json": json.dumps({"actions": actions}, indent=2) + "\n",
        "role_names": json.dumps(external_role_names(settings), indent=2) + "\n",
        "roles": roles,
    }


def render(vector: dict) -> str:
    return json.dumps(vector, sort_keys=True, ensure_ascii=False, indent=2) + "\n"


def expected_files() -> dict[Path, str]:
    files: dict[Path, str] = {}
    for group, name, path in iter_inputs():
        text = path.read_text(encoding="utf-8")
        context = input_context(text)
        for stage in tomllib.loads(text)["general"]["stages"]:
            out = OUT_DIR / group / ("%s.%s.json" % (name, stage))
            files[out] = render(build_vector(path, stage, context, out))
    return files


def existing_files() -> set[Path]:
    return set(OUT_DIR.rglob("*.json"))


def diff_files(expected: dict[Path, str]) -> list[str]:
    """commit 済みの vector との差 (相対 path と理由)"""
    problems = []
    for path, text in sorted(expected.items()):
        rel = path.relative_to(REPO_ROOT)
        if not path.is_file():
            problems.append("%s: ありません" % rel)
        elif path.read_text(encoding="utf-8") != text:
            problems.append("%s: 内容が違います" % rel)
    for path in sorted(existing_files() - set(expected)):
        problems.append("%s: 入力がありません (余分)" % path.relative_to(REPO_ROOT))
    return problems


@click.command()
@click.option("--check", is_flag=True, help="書かずに commit 済みの vector と比べる")
def main(check: bool):
    expected = expected_files()
    if check:
        problems = diff_files(expected)
        if problems:
            raise click.ClickException(
                "permissions vector が古いです (`just vectors` で再生成):\n  "
                + "\n  ".join(problems)
            )
        return
    for path in existing_files() - set(expected):
        path.unlink()
    for path, text in expected.items():
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")
    click.echo("%d 件の vector を書きました" % len(expected), err=True)


if __name__ == "__main__":
    main()
