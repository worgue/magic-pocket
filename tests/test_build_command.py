"""get_commit_hash (COMMIT_HASH env 優先 / git フル hash) のテスト。"""

import pytest

from pocket.context import get_commit_hash


def test_get_commit_hash_env_override(monkeypatch):
    """COMMIT_HASH 環境変数があればそれを返す (git に触らない)。"""
    monkeypatch.setenv("COMMIT_HASH", "deadbeefcafe")
    assert get_commit_hash() == "deadbeefcafe"


def test_get_commit_hash_uses_git(monkeypatch):
    """COMMIT_HASH 未設定なら git rev-parse HEAD の結果を返す。"""
    monkeypatch.delenv("COMMIT_HASH", raising=False)

    class _Result:
        returncode = 0
        stdout = "abc123def456\n"

    monkeypatch.setattr("subprocess.run", lambda *a, **k: _Result())
    assert get_commit_hash() == "abc123def456"


def test_get_commit_hash_raises_outside_git(monkeypatch):
    """git 取得失敗時は黙って unknown にせず例外で落とす。"""
    monkeypatch.delenv("COMMIT_HASH", raising=False)

    class _Result:
        returncode = 128
        stdout = ""

    monkeypatch.setattr("subprocess.run", lambda *a, **k: _Result())
    with pytest.raises(RuntimeError):
        get_commit_hash()
