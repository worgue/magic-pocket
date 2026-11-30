"""magic-pocket-cli (Python 版 CLI) の廃止の案内。

CLI は Rust の単一バイナリに移った。`pocket` をどの引数で呼んでも、移行の案内を
stderr に出して終了コード 2 で止まる。
"""

import sys

INSTALL_SH = "https://github.com/worgue/magic-pocket/raw/main/install.sh"
MESSAGE = f"""\
magic-pocket-cli (Python 版 CLI) は廃止しました。
`pocket` は Python の要らない単一バイナリになりました。コマンド名は同じです。

1. この Python 版を外す (どちらか):
     uv remove magic-pocket-cli
     pip uninstall magic-pocket-cli
2. 新しい CLI を入れる (X.Y.Z は magic-pocket と同じ版):
     curl -fsSL {INSTALL_SH} | sh -s -- X.Y.Z

0.49.0 より前の版から上げる場合は、先に magic-pocket-cli 0.49.0 の `pocket migrate` を
全 stage で実行してください (新しい CLI に `pocket migrate` はありません)。

手順: https://worgue.github.io/magic-pocket/guide/cli/#migrate-from-python-cli
"""


def main() -> int:
    sys.stderr.write(MESSAGE)
    return 2
