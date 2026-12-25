#!/usr/bin/env python3
"""Снимок модели: одна широкая запись JSONL + правила приёмки (§2 плана).

Правила, которые здесь закреплены (и которые нельзя ослабить молча):

* `None` — это «неизвестно», а не 0 и не 100. Отсутствие оценки не делает
  модель ни тупой, ни сильной; поэтому диапазонные проверки применяются только
  к не-`None` значениям.
* Снимок без `source_url` и `as_of` не принимается.
* Происхождение не выдумывается: `evidence_class='measured'` требует
  http(s)-URL источника, `synthetic` — URL со схемой `synthetic:`. Так
  тестовая строка не может притвориться замером, а замер не может притвориться
  страницей, которой никто не открывал.
* `free_route` трёхзначен: True / False / None (unknown). «Дешёвая цена» не
  равна «бесплатный маршрут».

В БД запись раскладывается не в длинную таблицу измерений, а в широкую строку
на размерность — ровно так, как её создаёт миграция 006 (см. `schema.py`).
"""

from __future__ import annotations

import datetime as _dt
import math
import re
from dataclasses import dataclass, asdict
from typing import Any

from . import schema

#: TTL свежести из §2: 90 дней.
TTL_DAYS = 90

_SOURCE_KINDS = ("aa", "lmarena", "provider-page", "benchmark", "manual")
_ISO_DATE = re.compile(r"^\d{4}-\d{2}-\d{2}$")
_NUMERIC_FIELDS = (
    "general", "coding", "agentic", "time_per_task_min", "cost_per_task_usd",
    "price_in", "price_out", "context",
)
_BOOL_FIELDS = ("tools", "vision", "reasoning")
_SCORE_BOUNDS = {"general": (0.0, 100.0), "coding": (0.0, 100.0), "agentic": (0.0, 100.0)}
_POSITIVE = ("time_per_task_min", "cost_per_task_usd", "price_in", "price_out", "context")

#: Размерности, в которые раскладывается оценка (совпадает с CHECK миграции).
DB_DIMENSIONS = ("general", "coding", "agentic")


class RecordError(ValueError):
    """Запись снимка не проходит приёмку."""


@dataclass(frozen=True)
class ModelRecord:
    provider: str
    model_id: str
    as_of: str
    source: str
    source_url: str
    evidence_class: str
    confidence: str = "low"
    aa_slug: str | None = None
    slug_alias: str | None = None
    general: float | None = None
    coding: float | None = None
    agentic: float | None = None
    time_per_task_min: float | None = None
    cost_per_task_usd: float | None = None
    price_in: float | None = None
    price_out: float | None = None
    context: int | None = None
    tools: bool | None = None
    vision: bool | None = None
    reasoning: bool | None = None
    free_route: bool | None = None
    raw_ref: str | None = None
    raw_sha256: str | None = None

    # -- приёмка ---------------------------------------------------------
    def validate(self) -> None:
        if not self.provider or not str(self.provider).strip():
            raise RecordError("provider is required")
        if not self.model_id or not str(self.model_id).strip():
            raise RecordError("model_id is required")
        if self.source not in _SOURCE_KINDS:
            raise RecordError(f"source must be one of {_SOURCE_KINDS}, got {self.source!r}")
        if not self.as_of or not _ISO_DATE.match(self.as_of):
            raise RecordError(f"as_of must be an ISO date (YYYY-MM-DD), got {self.as_of!r}")
        _dt.date.fromisoformat(self.as_of)  # календарная проверка, не только форма
        if not self.source_url:
            raise RecordError("source_url is required (a snapshot without provenance is not accepted)")
        if self.evidence_class not in schema.EVIDENCE_CLASSES:
            raise RecordError(f"evidence_class must be one of {schema.EVIDENCE_CLASSES}")
        if self.evidence_class == "measured":
            from urllib.parse import urlsplit
            parsed = urlsplit(self.source_url)
            if parsed.scheme not in ("http", "https") or not parsed.netloc:
                raise RecordError("measured evidence requires an absolute http(s) source_url")
        if self.evidence_class == "synthetic" and not self.source_url.startswith("synthetic:"):
            raise RecordError(
                "synthetic evidence must use a 'synthetic:' source_url so it can never "
                "masquerade as a captured page"
            )
        if self.confidence not in schema.CONFIDENCES:
            raise RecordError(f"confidence must be one of {schema.CONFIDENCES}")

        for name in _NUMERIC_FIELDS:
            value = getattr(self, name)
            if value is None:
                continue
            if isinstance(value, bool) or not isinstance(value, (int, float)):
                raise RecordError(f"{name} must be a number or null, got {value!r}")
            if not math.isfinite(value):
                raise RecordError(f"{name} must be finite")
            if name in _SCORE_BOUNDS:
                lo, hi = _SCORE_BOUNDS[name]
                if not (lo <= value <= hi):
                    raise RecordError(f"{name}={value} outside {lo}..{hi}")
            if name in _POSITIVE and value < 0:
                raise RecordError(f"{name} must be >= 0, got {value}")
        if self.context is not None and int(self.context) != self.context:
            raise RecordError("context must be an integer token count")

        for name in _BOOL_FIELDS:
            value = getattr(self, name)
            if value is not None and not isinstance(value, bool):
                raise RecordError(f"{name} must be true, false or null, got {value!r}")
        if self.free_route is not None and not isinstance(self.free_route, bool):
            raise RecordError("free_route must be true, false or null (unknown)")

        if self.raw_sha256 is not None and not re.match(r"^[0-9a-f]{64}$", self.raw_sha256):
            raise RecordError("raw_sha256 must be 64 lowercase hex chars")

    # -- сериализация ----------------------------------------------------
    def to_json(self) -> dict[str, Any]:
        # None не пишем: отсутствие ключа в JSONL означает unknown, и файл
        # остаётся читаемым. Обязательные поля всегда на месте.
        payload = {k: v for k, v in asdict(self).items() if v is not None}
        return payload

    @classmethod
    def from_json(cls, data: dict[str, Any]) -> "ModelRecord":
        known = set(cls.__dataclass_fields__)  # type: ignore[attr-defined]
        unknown = set(data) - known
        if unknown:
            raise RecordError(f"unknown snapshot fields: {sorted(unknown)}")
        rec = cls(**data)
        rec.validate()
        return rec

    # -- свежесть --------------------------------------------------------
    def is_stale(self, today: _dt.date | None = None) -> bool:
        return is_stale(self.as_of, today)

    def admits(self, cost_class: str, today: _dt.date | None = None) -> bool:
        """Просроченная оценка блокирует платный пул (§2)."""
        if cost_class in ("paid", "metered") and self.is_stale(today):
            return False
        return True


def is_stale(as_of: str, today: _dt.date | None = None) -> bool:
    """TTL 90 дней: `as_of` старше TTL от `today` — оценка просрочена."""
    today = today or _dt.date.today()
    return (today - _dt.date.fromisoformat(as_of)).days > TTL_DAYS


def freshness(as_of: str, today: _dt.date | None = None) -> str:
    return "stale" if is_stale(as_of, today) else "fresh"


def _flag(value: bool | None):
    return None if value is None else int(value)


def to_db_rows(rec: ModelRecord) -> list[tuple]:
    """Запись снимка -> строки `model_intelligence` в порядке `schema.SCORE_COLUMNS`.

    Одна строка на измеренную размерность. Если не измерено ни одной, но модель
    чем-то известна (контекст, цена, инструменты), пишется одна строка с
    `dimension='general'` и `score=NULL` — «модель известна, оценка unknown»,
    а не выдуманный ноль и не молчаливая потеря фактов.
    """
    known = [d for d in DB_DIMENSIONS if getattr(rec, d) is not None]
    dimensions = known or ["general"]
    rows = []
    for dimension in dimensions:
        score = getattr(rec, dimension)
        rows.append((
            rec.provider,
            rec.model_id,
            dimension,
            None if score is None else float(score),
            rec.as_of,
            rec.source,
            rec.source_url,
            rec.confidence,
            rec.aa_slug,
            rec.slug_alias,
            rec.time_per_task_min,
            rec.cost_per_task_usd,
            rec.price_in,
            rec.price_out,
            None if rec.context is None else int(rec.context),
            _flag(rec.tools),
            _flag(rec.vision),
            _flag(rec.reasoning),
            _flag(rec.free_route),
            rec.raw_ref,
        ))
    return rows
