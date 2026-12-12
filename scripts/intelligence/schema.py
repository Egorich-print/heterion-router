#!/usr/bin/env python3
"""Сопряжение Python-импортёра со схемой SQLite слоя интеллекта (W1/M1).

**Источник истины — миграция 006 в `crates/heterion-router-db/src/migrate.rs`.**
Здесь она повторена ровно в той форме, в которой таблица реально создаётся:
широкая строка на размерность, `score` nullable, факты — колонками 0/1/NULL
(unknown не равен false). Любое расхождение ловит `tests/test_schema_contract.py`,
который парсит `migrate.rs` и сравнивает набор колонок.

Почему вся SQL — в одном модуле: импортёр, CLI и тесты не должны отражать схему
по-своему. Меняется колонка — меняется `migrate.rs` и этот файл, одним diff.

Два поля снимка живут **только в JSONL**, потому что колонки под них в
миграции пока нет:

* `evidence_class` — `synthetic`/`measured`. Граница безопасности проходит по
  импортёру: synthetic-снимок не принимается без `--allow-synthetic`, поэтому
  в рабочую БД он не попадает. В самой таблице отличить строки нельзя —
  это известный пробел, запрошенный у schema-агента;
* `raw_sha256` — хэш сырого текста; `raw_ref` в таблице есть, хэш — в JSONL и
  рядом с файлом (`<slug>.txt.sha256`).
"""

from __future__ import annotations

#: Ровно CHECK миграции 006.
DIMENSIONS: tuple[str, ...] = ("general", "coding", "agentic", "vision")
CONFIDENCES: tuple[str, ...] = ("high", "medium", "low")
EVIDENCE_CLASSES: tuple[str, ...] = ("synthetic", "measured")

#: Колонки, которые импортёр пишет (порядок = порядок INSERT ниже).
SCORE_COLUMNS: tuple[str, ...] = (
    "provider", "model_id", "dimension", "score", "as_of", "source",
    "source_url", "confidence", "aa_slug", "slug_alias", "time_per_task_min",
    "cost_per_task_usd", "price_in", "price_out", "context", "tools", "vision",
    "reasoning", "free_route", "raw_ref",
)

#: Поля снимка, у которых нет колонки в БД (см. docstring).
FILE_ONLY_FIELDS: tuple[str, ...] = ("evidence_class", "raw_sha256")

#: Колонки, по которым две строки одного ключа должны совпасть, чтобы импорт
#: считался повтором.
COMPARABLE_COLUMNS: tuple[str, ...] = SCORE_COLUMNS

TABLE = "model_intelligence"
LATEST_VIEW = "model_intelligence_latest"

#: DDL миграции 006, повторённый для тестовых/пустых БД.
SCHEMA_SQL = """
CREATE TABLE IF NOT EXISTS model_intelligence (
    id INTEGER PRIMARY KEY,
    provider TEXT NOT NULL CHECK (length(trim(provider)) > 0),
    model_id TEXT NOT NULL CHECK (length(trim(model_id)) > 0),
    dimension TEXT NOT NULL
        CHECK (dimension IN ('general', 'coding', 'agentic', 'vision')),
    score REAL CHECK (score IS NULL OR (score >= 0 AND score <= 100)),
    as_of TEXT NOT NULL
        CHECK (as_of GLOB '[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]*'),
    source TEXT NOT NULL CHECK (length(trim(source)) > 0),
    source_url TEXT NOT NULL CHECK (length(trim(source_url)) > 0),
    confidence TEXT
        CHECK (confidence IS NULL OR confidence IN ('high', 'medium', 'low')),
    aa_slug TEXT,
    slug_alias TEXT,
    time_per_task_min REAL
        CHECK (time_per_task_min IS NULL OR time_per_task_min >= 0),
    cost_per_task_usd REAL
        CHECK (cost_per_task_usd IS NULL OR cost_per_task_usd >= 0),
    price_in REAL CHECK (price_in IS NULL OR price_in >= 0),
    price_out REAL CHECK (price_out IS NULL OR price_out >= 0),
    context INTEGER CHECK (context IS NULL OR context > 0),
    tools INTEGER CHECK (tools IS NULL OR tools IN (0, 1)),
    vision INTEGER CHECK (vision IS NULL OR vision IN (0, 1)),
    reasoning INTEGER CHECK (reasoning IS NULL OR reasoning IN (0, 1)),
    free_route INTEGER CHECK (free_route IS NULL OR free_route IN (0, 1)),
    raw_ref TEXT,
    imported_at TEXT NOT NULL DEFAULT (datetime('now')),
    UNIQUE (provider, model_id, dimension, as_of, source)
);
CREATE INDEX IF NOT EXISTS idx_model_intelligence_identity
    ON model_intelligence (provider, model_id, dimension, as_of DESC);
CREATE VIEW IF NOT EXISTS model_intelligence_latest AS
SELECT *
FROM model_intelligence AS mi
WHERE mi.id = (
    SELECT cand.id
    FROM model_intelligence AS cand
    WHERE cand.provider = mi.provider
      AND cand.model_id = mi.model_id
      AND cand.dimension = mi.dimension
    ORDER BY cand.as_of DESC, cand.id DESC
    LIMIT 1
);
"""

_COLS = ", ".join(SCORE_COLUMNS)
_PLACEHOLDERS = ", ".join(f"?{i}" for i in range(1, len(SCORE_COLUMNS) + 1))

INSERT_SQL = f"INSERT INTO {TABLE} ({_COLS}) VALUES ({_PLACEHOLDERS})"

SELECT_SQL = f"""
SELECT {_COLS} FROM {TABLE}
WHERE provider = ?1 AND model_id = ?2 AND dimension = ?3 AND as_of = ?4 AND source = ?5
"""

REQUIRED_TABLES: tuple[str, ...] = (TABLE, LATEST_VIEW)


def table_names(conn) -> set[str]:
    rows = conn.execute(
        "SELECT name FROM sqlite_master WHERE type IN ('table','view')"
    ).fetchall()
    return {r[0] for r in rows}


def init_schema(conn) -> None:
    """Создать схему в тестовой/пустой БД. В рабочей БД это делает migrate.rs."""
    conn.executescript(SCHEMA_SQL)
