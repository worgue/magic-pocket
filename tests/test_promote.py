"""is_working_tree_dirty (build の dirty チェック用ヘルパ) のテスト。"""

from pocket.context import is_working_tree_dirty


def test_is_working_tree_dirty(monkeypatch):
    """porcelain 出力の有無で dirty を判定。git 外 (非 0 終了) は False。"""

    def _fake(stdout, returncode=0):
        class _Result:
            stdout: str
            returncode: int

        r = _Result()
        r.stdout = stdout
        r.returncode = returncode
        return r

    monkeypatch.setattr("subprocess.run", lambda *a, **k: _fake(" M foo.py\n"))
    assert is_working_tree_dirty() is True

    monkeypatch.setattr("subprocess.run", lambda *a, **k: _fake(""))
    assert is_working_tree_dirty() is False

    monkeypatch.setattr("subprocess.run", lambda *a, **k: _fake("", returncode=128))
    assert is_working_tree_dirty() is False
