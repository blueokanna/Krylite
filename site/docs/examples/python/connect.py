import sqlite3
import sys
from contextlib import closing
from pathlib import Path


PUT = """
INSERT INTO readings(client, value) VALUES (?, ?)
ON CONFLICT(client) DO UPDATE SET value = excluded.value
"""


def run(path: Path) -> None:
    uri = path.resolve().as_uri() + "?mode=rw"
    with closing(sqlite3.connect(uri, uri=True, autocommit=True, timeout=5.0)) as db:
        db.execute("PRAGMA synchronous = FULL")
        db.execute("PRAGMA foreign_keys = ON")
        db.execute("PRAGMA trusted_schema = OFF")
        for value, finish in ((42, "COMMIT"), (99, "ROLLBACK")):
            db.execute("BEGIN IMMEDIATE")
            try:
                db.execute(PUT, ("python", value))
                db.execute(finish)
            except sqlite3.Error:
                if db.in_transaction:
                    db.execute("ROLLBACK")
                raise
        row = db.execute("SELECT value FROM readings WHERE client = ?", ("python",)).fetchone()
        if row != (42,):
            raise RuntimeError(f"python: expected (42,), found {row!r}")
        print("python = 42")


if __name__ == "__main__":
    if len(sys.argv) != 2:
        raise SystemExit("usage: python connect.py PATH")
    run(Path(sys.argv[1]))
