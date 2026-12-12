#!/usr/bin/env bash
set -euo pipefail
umask 077

DB_PATH="${PASS_SYNC_DB_PATH:-/var/lib/pass-sync/pass_sync.sqlite3}"
BACKUP_ROOT="${PASS_SYNC_BACKUP_DIR:-/var/lib/pass-sync/backups}"
STAMP="$(date +%Y%m%d-%H%M%S)"
DEST="${BACKUP_ROOT}/${STAMP}"

install -d -m 0700 "${DEST}"
python3 - "${DB_PATH}" "${DEST}/pass_sync.sqlite3" <<'PY'
import contextlib
import os
import sqlite3
import sys

# 标准库在线备份包含已提交的 WAL，缺少 sqlite3 命令也不能退回文件复制。
source_path, destination = sys.argv[1:]
if not os.path.isfile(source_path):
    raise SystemExit("backup source database does not exist")
with contextlib.closing(sqlite3.connect(source_path)) as source:
    with contextlib.closing(sqlite3.connect(destination)) as backup:
        source.backup(backup)
        result = backup.execute("PRAGMA integrity_check;").fetchone()[0]
if result != "ok":
    raise SystemExit(f"backup integrity check failed: {result}")
os.chmod(destination, 0o600)
print(f"backup integrity: {result}")
PY

find "${BACKUP_ROOT}" -mindepth 1 -maxdepth 1 -type d -mtime +30 -exec rm -rf {} +
echo "同步数据库备份完成：${DEST}"
