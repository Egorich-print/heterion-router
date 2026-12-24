#!/usr/bin/env python3
"""Атомарный append-only импорт снимка в SQLite (§2 плана).

Импорт — одна транзакция: либо все строки снимка легли, либо ничего.

Политика совпадает с Rust `repos.rs::insert_model_intelligence`: идентичный
повтор того же ключа — no-op, те же ключевые поля с другими значениями —
**конфликт**, потому что тихая правка истории уничтожает происхождение.
Миграция 008 запрещает такой rewrite триггером; Python проверяет записи до
вставки и откатывает весь снимок при конфликте. Новое измерение получает
новую `as_of`.

Synthetic-строки по умолчанию не принимаются: они существуют для тестов, и
попадание тестовой оценки в рабочую БД сломало бы роутинг незаметно (колонки
под evidence_class в миграции 006 нет, поэтому граница проходит здесь).
"""

from __future__ import annotations

import sqlite3
from dataclasses import dataclass, field

from . import schema, snapshot
from .records import ModelRecord, to_db_rows


class ImportError_(RuntimeError):
    pass


@dataclass
class ImportResult:
    rows_inserted: int = 0
    rows_skipped: int = 0
    records: int = 0
    applied: bool = False
    conflicts: list[str] = field(default_factory=list)

    def summary(self) -> dict:
        return {
            "records": self.records,
            "rows_inserted": self.rows_inserted,
            "rows_skipped": self.rows_skipped,
            "applied": self.applied,
            "conflicts": self.conflicts,
        }


def _require_schema(conn: sqlite3.Connection) -> None:
    present = schema.table_names(conn)
    missing = [t for t in schema.REQUIRED_TABLES if t not in present]
    if missing:
        raise ImportError_(
            "schema is not applied: missing " + ", ".join(missing) +
            "; run the heterion-router-db migrations (schema-агент) first"
        )


def _same(existing, incoming) -> bool:
    """Сравнить значение БД с тем, что мы хотим записать (int 1 == bool True)."""
    if existing is None or incoming is None:
        return existing is None and incoming is None
    if isinstance(existing, (int, float)) and isinstance(incoming, (int, float)):
        return float(existing) == float(incoming)
    return existing == incoming


def import_records(
    conn: sqlite3.Connection,
    records: list[ModelRecord],
    *,
    allow_synthetic: bool = False,
    apply: bool = False,
) -> ImportResult:
    """Импортировать записи. `apply=False` — разведка с откатом."""
    if not records:
        raise ImportError_("empty snapshot")
    for rec in records:
        rec.validate()
        try:
            snapshot.verify_raw_evidence(rec)
        except snapshot.SnapshotError as exc:
            raise ImportError_(f"{rec.provider}/{rec.model_id}: {exc}") from exc
        if rec.evidence_class == "synthetic" and not allow_synthetic:
            raise ImportError_(
                f"{rec.provider}/{rec.model_id}: synthetic evidence refused; "
                "pass --allow-synthetic for tests only"
            )
    _require_schema(conn)

    result = ImportResult(records=len(records))
    previous_isolation = conn.isolation_level
    conn.isolation_level = None
    try:
        conn.execute("BEGIN IMMEDIATE")
        for rec in records:
            for row in to_db_rows(rec):
                key = (rec.provider, rec.model_id, row[2], rec.as_of, rec.source)
                existing = conn.execute(schema.SELECT_SQL, key).fetchone()
                if existing is not None:
                    mismatched = [
                        (schema.SCORE_COLUMNS[i], existing[i], row[i])
                        for i in range(len(row))
                        if not _same(existing[i], row[i])
                    ]
                    if mismatched:
                        col, old, new = mismatched[0]
                        result.conflicts.append(
                            f"{rec.provider}/{rec.model_id}/{row[2]}@{rec.as_of}"
                            f"[{rec.source}] {col}: {old!r} != {new!r}"
                        )
                        continue
                    result.rows_skipped += 1
                    continue
                conn.execute(schema.INSERT_SQL, row)
                result.rows_inserted += 1

        if result.conflicts:
            conn.execute("ROLLBACK")
            raise ImportError_(
                "append-only conflict: refusing to rewrite history — "
                + "; ".join(result.conflicts[:10])
            )
        if apply:
            conn.execute("COMMIT")
            result.applied = True
        else:
            conn.execute("ROLLBACK")
    except BaseException:
        try:
            conn.execute("ROLLBACK")
        except sqlite3.OperationalError:
            pass
        raise
    finally:
        conn.isolation_level = previous_isolation
    return result


def latest_scores(conn: sqlite3.Connection, provider: str, model_id: str) -> dict[str, float | None]:
    """Свежие оценки по модели из view: dimension -> score (None = unknown)."""
    rows = conn.execute(
        f"SELECT dimension, score FROM {schema.LATEST_VIEW} WHERE provider=? AND model_id=?",
        (provider, model_id),
    ).fetchall()
    return {dim: score for dim, score in rows}
