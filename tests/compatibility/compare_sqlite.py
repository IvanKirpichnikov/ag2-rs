"""Check both directions using only a copy of a closed AG2 database."""

import asyncio
import json
import sqlite3
import subprocess
from contextlib import closing
from importlib.metadata import version
from pathlib import Path
from tempfile import TemporaryDirectory

from ag2.knowledge.sqlite import SqliteKnowledgeStore

ROOT = Path(__file__).resolve().parents[2]
KEY = "/слова/%_/hello"


def schema(path):
    with closing(sqlite3.connect(path)) as db:
        assert db.execute("PRAGMA integrity_check").fetchall() == [("ok",)]
        assert db.execute("SELECT DISTINCT typeof(content) FROM entries").fetchall() == [("blob",)]
        return db.execute("PRAGMA table_info(entries)").fetchall()


async def compare(directory):
    source = directory / "python.db"
    copy = directory / "copy.db"
    fresh = directory / "rust.db"
    python = SqliteKnowledgeStore(source)
    try:
        assert await python.read(KEY) is None
        await python.write(KEY, "ёж")
        assert await python.append(KEY, "🐍") == 4
        await python.write("/слова/%_/obsolete/info", "old")
        await python.write("/слова/X1/obsolete/info", "keep")
        before = await python.list_versions_under("/")
        original = await python.read(KEY)
        prefix = await python.read_range(KEY, 0, 4)
    finally:
        python.close()
    snapshot = source.read_bytes()
    result = json.loads(subprocess.check_output([
        "cargo", "run", "--quiet", "--locked", "-p", "ag2-sqlite",
        "--example", "compatibility", "--", str(directory),
    ], cwd=ROOT))
    assert source.read_bytes() == snapshot
    assert result["before"] == before
    assert result["original"] == original
    assert result["range"] == prefix
    assert result["offset"] == len(original.encode())
    assert schema(source) == schema(copy) == schema(fresh)
    reopened = SqliteKnowledgeStore(copy)
    rust = SqliteKnowledgeStore(fresh)
    try:
        assert await reopened.read(KEY) == original + " + Rust"
        assert await reopened.read("/rust") == "привет"
        assert await reopened.list("/слова/%_") == result["children"] == ["hello"]
        assert await reopened.read("/слова/X1/obsolete/info") == "keep"
        assert await reopened.list_versions_under("/") == result["after"]
        assert result["after"][KEY] > max(before.values())
        assert await rust.read("/from/rust") == "ёж!"
        assert await rust.append("/from/rust", " 🐍") == 5
        assert await rust.read("/from/rust") == "ёж! 🐍"
    finally:
        reopened.close()
        rust.close()


if __name__ == "__main__":
    assert version("ag2") == "1.4.5"
    with TemporaryDirectory() as name:
        asyncio.run(compare(Path(name)))
    print("SQLite: Python → copy → Rust → Python and fresh Rust → Python OK")
