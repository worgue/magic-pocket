"""`pocket.__version__` とパッケージメタデータの同期検証。

過去に `pocket/__init__.py` の手書き `__version__` が version bump から漏れ、
古いバージョンを表示したことがある (0.2.0 で発覚、0.2.1 でメタデータ由来に変更)。
手書き定数への先祖返りを検知する。
"""

from importlib.metadata import version

from pocket import __version__


def test_version_matches_package_metadata():
    assert __version__ == version("magic-pocket")
