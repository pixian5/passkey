"""在线备份必须包含尚未检查点的事务，不依赖额外 sqlite3 命令。"""

import contextlib
import os
from pathlib import Path
import sqlite3
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]


@unittest.skipUnless(os.name == "posix", "备份脚本在 Linux/Unix 环境执行")
class OnlineBackupTests(unittest.TestCase):
    def test_open_wal_database_restores_all_committed_rows(self):
        with tempfile.TemporaryDirectory() as directory:
            work = Path(directory)
            source_path = work / "source.sqlite3"
            with contextlib.closing(sqlite3.connect(source_path)) as source:
                source.execute("PRAGMA journal_mode=WAL")
                source.execute("PRAGMA wal_autocheckpoint=0")
                source.execute("CREATE TABLE records (id INTEGER PRIMARY KEY, value TEXT)")
                source.executemany("INSERT INTO records(value) VALUES (?)", [(f"synthetic-{i}",) for i in range(20)])
                source.commit()
                self.assertTrue(Path(str(source_path) + "-wal").is_file())
                subprocess.run(
                    ["bash", str(ROOT / "apps/sync_server_ubuntu/backup_sync_db.sh")],
                    env={**os.environ, "PASS_SYNC_DB_PATH": str(source_path), "PASS_SYNC_BACKUP_DIR": str(work / "backups")},
                    check=True, capture_output=True, text=True, timeout=15,
                )
                backups = list((work / "backups").glob("*/pass_sync.sqlite3"))
                self.assertEqual(len(backups), 1)
                with contextlib.closing(sqlite3.connect(backups[0])) as restored:
                    self.assertEqual(source.execute("SELECT * FROM records").fetchall(), restored.execute("SELECT * FROM records").fetchall())
                self.assertEqual(backups[0].stat().st_mode & 0o777, 0o600)

    def test_missing_source_cannot_be_reported_as_a_successful_backup(self):
        with tempfile.TemporaryDirectory() as directory:
            work = Path(directory)
            source = work / "missing.sqlite3"
            result = subprocess.run(
                ["bash", str(ROOT / "apps/sync_server_ubuntu/backup_sync_db.sh")],
                env={**os.environ, "PASS_SYNC_DB_PATH": str(source), "PASS_SYNC_BACKUP_DIR": str(work / "backups")},
                capture_output=True, text=True, timeout=15,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertFalse(source.exists())
