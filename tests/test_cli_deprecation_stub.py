"""PyPI の magic-pocket-cli は、何を渡しても移行の案内を出して exit 2 する。"""

import subprocess
import sys
from pathlib import Path

PACKAGE = Path(__file__).resolve().parent.parent / "packages/magic-pocket-cli"
# entry point (`pocket = "pocket_cli:main"`) の wrapper と同じ呼び方
WRAPPER = "import sys; from pocket_cli import main; sys.exit(main())"


def test_stub_guides_to_rust_cli():
    for args in ([], ["deploy", "--stage=prod"], ["--help"], ["--version"]):
        result = subprocess.run(  # noqa: S603 sys.executable + 固定スクリプト
            [sys.executable, "-S", "-c", WRAPPER, *args],
            cwd=PACKAGE,
            capture_output=True,
            text=True,
        )
        assert result.returncode == 2, result.stderr
        assert result.stdout == ""
        for text in (
            "install.sh | sh -s -- X.Y.Z",
            "uv remove magic-pocket-cli",
            "pip uninstall magic-pocket-cli",
            "0.49.0 の `pocket migrate`",
            "guide/cli/#migrate-from-python-cli",
        ):
            assert text in result.stderr
