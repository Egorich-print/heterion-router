#!/usr/bin/env python3
"""Импорт проверенного снимка в SQLite.

    scripts/intelligence/import_snapshot.py --snapshot docs/research/intelligence/snapshots/2026-12-11.jsonl --db /tmp/test.db --init-schema --allow-synthetic
    scripts/intelligence/import_snapshot.py --snapshot <path> --db <path> --apply

По умолчанию — dry-run: строками считается то, что легло бы, и всё
откатывается. Запись в рабочую БД — только явным `--apply`.
"""

from __future__ import annotations

import argparse
import json
import sqlite3
import sys
from pathlib import Path

if __package__ in (None, ""):  # запуск как скрипта, а не как модуля пакета
    sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
    from intelligence import schema, snapshot  # type: ignore
    from intelligence.importer import ImportError_, import_records  # type: ignore
else:
    from . import schema, snapshot
    from .importer import ImportError_, import_records


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description="Import an intelligence snapshot into SQLite.")
    parser.add_argument("--snapshot", required=True, type=Path)
    parser.add_argument("--db", required=True, type=Path, help="explicit path; no production default")
    parser.add_argument("--init-schema", action="store_true",
                        help="create the tables (tests/empty DBs only)")
    parser.add_argument("--allow-synthetic", action="store_true")
    parser.add_argument("--apply", action="store_true", help="write; otherwise dry-run")
    parser.add_argument("--expect-sha256", default=None,
                        help="refuse if the snapshot file hash differs")
    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    try:
        records = snapshot.read_snapshot(args.snapshot)
    except (snapshot.SnapshotError, OSError) as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2

    if args.expect_sha256:
        actual = snapshot.sha256_bytes(args.snapshot.read_bytes())
        if actual != args.expect_sha256:
            print(f"error: snapshot sha256 {actual} != expected {args.expect_sha256}", file=sys.stderr)
            return 2

    args.db.parent.mkdir(parents=True, exist_ok=True)
    conn = sqlite3.connect(args.db)
    try:
        if args.init_schema:
            schema.init_schema(conn)
        result = import_records(
            conn, records,
            allow_synthetic=args.allow_synthetic,
            apply=args.apply,
        )
    except ImportError_ as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2
    finally:
        conn.close()

    print(json.dumps(result.summary(), ensure_ascii=False, sort_keys=True))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
