"""`pocket django init` が書くファイルの内容と、上書きの確認。

期待する内容は `tests/data/django_init_files.json` (雛形から最初に生成したときの
固定値)。`crates/pocket-cli/templates/init/` を意図して変えたら、この JSON も直す。
SECRET_KEY は乱数なので行ごと伏せて比べる (形だけ確かめる)。
django-environ の有無は project の Python (PATH の `uv`) に聞くので、PATH の `uv` を
差し替える。
"""

from __future__ import annotations

import json
import os
import re
import subprocess
from pathlib import Path

import pytest

FILES = ["pocket.toml", "pocket.Dockerfile", "myproj/settings.py", ".env"]
GENERATED = json.loads(
    (Path(__file__).parent / "data/django_init_files.json").read_text(encoding="utf-8")
)
GENERATE, EXISTING = "generate", "existing"
SECRET_KEY_LINE = re.compile(r"^SECRET_KEY=(.*)$", re.MULTILINE)
SECRET_KEY_CHARS = "abcdefghijklmnopqrstuvwxyz0123456789!@#$%^&*(-_=+)"


def _project(root: Path, dotenv: str | None, existing: bool = False) -> Path:
    project = root / "myproj"
    (project / "myproj").mkdir(parents=True)
    if dotenv is not None:
        (project / ".env").write_text(dotenv)
    if existing:
        for name in FILES[:3]:
            (project / name).write_text("KEEP\n")
    return project


def _snapshot(project: Path) -> dict[str, str | None]:
    result: dict[str, str | None] = {}
    for name in FILES:
        path = project / name
        result[name] = path.read_bytes().decode() if path.exists() else None
    return result


def _run_rust(
    binary: Path, project: Path, answers: str, environ: bool, tmp_path: Path
) -> None:
    # Rust 版は PATH の uv で `uv run python -c …` を実行して environ の有無を聞く
    fake_bin = tmp_path / ("bin-yes" if environ else "bin-no")
    fake_bin.mkdir(exist_ok=True)
    uv = fake_bin / "uv"
    uv.write_text("#!/bin/sh\nexit %d\n" % (0 if environ else 1))
    uv.chmod(0o755)
    env = {**os.environ, "PATH": "%s:%s" % (fake_bin, os.environ["PATH"])}
    subprocess.run(  # noqa: S603 shell=False + 制御された引数
        [str(binary), "django", "init"],
        cwd=project,
        input=answers.encode(),
        env=env,
        check=True,
        capture_output=True,
    )


def _mask_secret_key(files: dict[str, str | None]) -> dict[str, str | None]:
    dotenv = files[".env"]
    if dotenv is None:
        return files
    return {**files, ".env": SECRET_KEY_LINE.sub("SECRET_KEY=<masked>", dotenv)}


def _expected(
    written: dict[str, str | None], dotenv: str | None
) -> dict[str, str | None]:
    existing = {**dict.fromkeys(FILES[:3], "KEEP\n"), ".env": dotenv}
    return {
        name: GENERATED[name]
        if how == GENERATE
        else (existing[name] if how == EXISTING else None)
        for name, how in written.items()
    }


@pytest.mark.parametrize(
    ("dotenv", "answers", "environ", "existing", "written"),
    [
        # .env が無い: 内容を見ずに作る
        (None, "n\ny\n", True, False, (GENERATE, GENERATE, GENERATE, GENERATE)),
        # .env が無い: 内容を見て作らない
        (None, "y\nn\n", True, False, (GENERATE, GENERATE, GENERATE, None)),
        # .env がある: 上書きする (消す内容も表示する)
        (
            "OLD=1\n",
            "n\ny\ny\ny\n",
            True,
            False,
            (GENERATE, GENERATE, GENERATE, GENERATE),
        ),
        # .env がある: 上書きしない
        ("OLD=1\n", "n\ny\nn\n", True, False, (GENERATE, GENERATE, GENERATE, EXISTING)),
        # django-environ が無い: settings.py と .env は書かない
        ("OLD=1\n", "", False, False, (GENERATE, GENERATE, None, EXISTING)),
        # 既存の pocket.toml は残す・pocket.Dockerfile は上書き・settings.py は残す
        (
            None,
            "n\ny\nn\nn\nn\n",
            True,
            True,
            (EXISTING, GENERATE, EXISTING, None),
        ),
        # django-environ が無い: 既存の pocket.toml / pocket.Dockerfile を上書きする
        (None, "y\ny\n", False, True, (GENERATE, GENERATE, EXISTING, None)),
    ],
)
def test_init_writes_expected_files(
    pocket_rs_bin, tmp_path, dotenv, answers, environ, existing, written
):
    project = _project(tmp_path / "rs", dotenv, existing)
    _run_rust(pocket_rs_bin, project, answers, environ, tmp_path)

    files = _snapshot(project)
    expected = _expected(dict(zip(FILES, written, strict=True)), dotenv)
    assert _mask_secret_key(files) == expected
    if written[3] == GENERATE:
        assert files[".env"] is not None
        match = SECRET_KEY_LINE.search(files[".env"])
        assert match is not None
        key = match.group(1)
        assert len(key) == 50
        assert set(key) <= set(SECRET_KEY_CHARS)
