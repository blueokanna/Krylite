"""Run with unittest and set KRYLITE_BRIDGE_LIBRARY to the built library path."""

import os
import subprocess
import sys
import unittest
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from tempfile import TemporaryDirectory

from krylite import KryliteError, connect


class BridgeTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.library = os.environ.get("KRYLITE_BRIDGE_LIBRARY")
        if not cls.library:
            raise unittest.SkipTest("Set KRYLITE_BRIDGE_LIBRARY to the Krylite native library path")

    def test_bound_values_and_snapshot(self):
        with connect(self.library) as db:
            db.execute("CREATE TABLE readings (id INTEGER PRIMARY KEY, score REAL, label TEXT, body BLOB, note TEXT)")
            first = (-(1 << 63), 2.5, "caf\u00e9\0's", b"\0\xff", None)
            second = ((1 << 63) - 1, -0.5, "", b"", "text")
            insert = "INSERT INTO readings VALUES (?, ?, ?, ?, ?)"
            self.assertEqual(db.execute(insert, first).changes, 1)
            self.assertEqual(db.execute(insert, second).changes, 1)
            result = db.execute("SELECT id, score, label, body, note FROM readings ORDER BY id")
            empty = db.execute("SELECT label FROM readings WHERE id = ?", (0,))
            db.execute("DELETE FROM readings")

        self.assertEqual(result.columns, ("id", "score", "label", "body", "note"))
        self.assertIsNone(result.changes)
        self.assertEqual(result.rows, (first, second))
        self.assertEqual(tuple(map(type, result.rows[0])), (int, float, str, bytes, type(None)))
        self.assertEqual((empty.columns, empty.rows, empty.changes), (("label",), (), None))

    def test_transaction_rollback_and_thread_ownership(self):
        with connect(self.library) as db, ThreadPoolExecutor(max_workers=1) as pool:
            db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY)")
            with db.transaction() as tx:
                tx.execute("INSERT INTO t VALUES (?)", (1,))
                with self.assertRaisesRegex(RuntimeError, "nested"):
                    with db.transaction():
                        self.fail("nested transaction entered")
                with self.assertRaisesRegex(RuntimeError, "another thread"):
                    pool.submit(db.execute, "SELECT * FROM t").result(timeout=5)
                with self.assertRaisesRegex(RuntimeError, "during a transaction"):
                    db.close()

            with self.assertRaisesRegex(ValueError, "rollback marker"):
                with db.transaction():
                    db.execute("INSERT INTO t VALUES (?)", (2,))
                    raise ValueError("rollback marker")
            result = pool.submit(db.execute, "SELECT id FROM t ORDER BY id").result(timeout=5)
            self.assertEqual(result.rows, ((1,),))

    def test_errors_and_close(self):
        with connect(self.library) as db:
            db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY)")
            db.execute("INSERT INTO t VALUES (1)")
            query = "SELECT id FROM t WHERE id = ?"
            with self.assertRaises(KryliteError) as raised:
                db.execute(query)
            error = raised.exception
            self.assertEqual(error.operation, "krylite_execute")
            self.assertEqual(error.code, 20)
            self.assertEqual(error.status, (error.detail << 32) | 20)
            prefix = "/* caf\u00e9 */ SELECT "
            with self.assertRaises(KryliteError) as syntax:
                db.execute(prefix + "@")
            self.assertEqual(syntax.exception.operation, "krylite_prepare")
            self.assertEqual(syntax.exception.code, 22)
            self.assertEqual(syntax.exception.detail, len(prefix.encode("utf-8")))
            with self.assertRaises(OverflowError):
                db.execute(query, (1 << 63,))
            self.assertEqual(db.execute(query, (1,)).rows, ((1,),))

        db.close()
        with self.assertRaisesRegex(RuntimeError, "closed"):
            db.execute("SELECT 1")

    def test_durable_open_and_checkpoint(self):
        with TemporaryDirectory(prefix="krylite-test-", dir=Path(__file__).resolve().parent) as path:
            with connect(self.library, path) as db:
                with db.transaction():
                    db.execute("CREATE TABLE payloads (id INTEGER PRIMARY KEY, body BLOB)")
                    db.execute("INSERT INTO payloads VALUES (?, ?)", (1, memoryview(b"\x00\x80")))
                db.checkpoint()
            with connect(self.library, path) as reopened:
                self.assertEqual(reopened.execute("SELECT body FROM payloads").rows, ((b"\x00\x80",),))

    def test_durable_open_is_busy_in_another_process(self):
        directory = Path(__file__).resolve().parent
        child = """
import sys
from krylite import KryliteError, connect

try:
    with connect(sys.argv[1], sys.argv[2]):
        print("opened")
except KryliteError as error:
    print(error.operation, error.code)
"""
        with TemporaryDirectory(prefix="krylite-lock-", dir=directory) as path:
            args = [sys.executable, "-B", "-c", child, str(Path(self.library).resolve()), path]
            with connect(self.library, path):
                busy = subprocess.run(args, cwd=directory, capture_output=True, text=True, timeout=10)
                self.assertEqual(busy.returncode, 0, busy.stderr)
                self.assertEqual(busy.stdout.strip(), "krylite_open 9")

            reopened = subprocess.run(args, cwd=directory, capture_output=True, text=True, timeout=10)
            self.assertEqual(reopened.returncode, 0, reopened.stderr)
            self.assertEqual(reopened.stdout.strip(), "opened")


if __name__ == "__main__":
    unittest.main()
