"""django の storage の解決の共有 test vector (tests/data/django_storages) の検査。

runtime の `get_storages` を変えたら `just vectors` で vector を作り直し、CLI 側
(`crates/pocket-cli/src/django/storage.rs`) を直して両方のテストを green にする。
"""

import subprocess
import sys
from pathlib import Path

GENERATOR = (
    Path(__file__).resolve().parent / "vectors/generate_django_storages_vectors.py"
)


def test_django_storages_vectors_are_up_to_date():
    res = subprocess.run(  # noqa: S603 sys.executable + 固定スクリプト
        [sys.executable, str(GENERATOR), "--check"],
        capture_output=True,
        text=True,
    )
    assert res.returncode == 0, res.stderr
