"""Recompute reviewed expected rows with the independent SQLite window executor."""
from pathlib import Path
import sqlite3

root = Path(__file__).resolve().parent
db = sqlite3.connect(":memory:")
db.executescript((root / "setup.sql").read_text())
for name in ("shared", "postgres"):
    queries = (root / (name + ".sql")).read_text().split(";")
    lines = [" ".join("NULL" if x is None else str(x) for x in row)
             for sql in queries if sql.strip() for row in db.execute(sql)]
    expected = (root / (name + ".txt")).read_text().splitlines()
    if not lines or lines != expected:
        raise SystemExit(f"unexpected {name} results")
    print(f"SQLite {sqlite3.sqlite_version} verified {name} ({len(lines)} rows)")
