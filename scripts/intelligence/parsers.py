#!/usr/bin/env python3
"""Разбор текста страницы Artificial Analysis -> поля снимка (§7 плана).

Правило одно: **никаких догадок**. Регулярки нацелены на текстовые строки
страницы, а не на JS-графики. Нет строки — поле остаётся `None`; страница не
узнана — `status='source_failed'`, и вызывающий код не имеет права собрать
из неё запись.

Внимание: точные формулировки AA здесь — гипотеза по §7 плана
(«scores N on the Artificial Analysis Intelligence Index»), а не замер живой
страницы. До первого `--confirm`-прогона формат считается неподтверждённым;
это записано и в `sources.json` (`parser_status`).
"""

from __future__ import annotations

import re
from dataclasses import dataclass, field

#: Страница узнаётся по названию проекта: без него это чужой/сломанный HTML.
_PAGE_MARKER = re.compile(r"artificial\s+analysis", re.IGNORECASE)

_PATTERNS: dict[str, str] = {
    "general": r"scores?\s+(\d{1,3})\s+on\s+the\s+Artificial\s+Analysis\s+Intelligence\s+Index",
    "coding": r"scores?\s+(\d{1,3})\s+on\s+the\s+Artificial\s+Analysis\s+Coding\s+Index",
    "agentic": r"scores?\s+(\d{1,3})\s+on\s+the\s+Artificial\s+Analysis\s+Agentic\s+Index",
    "time_per_task_min": r"time\s+per\s+task:\s*(\d+(?:\.\d+)?)\s*(?:minutes|mins?|min)\b",
    "cost_per_task_usd": r"cost\s+per\s+task:\s*\$\s*(\d+(?:\.\d+)?)",
    "price_in": r"input\s+price:\s*\$\s*(\d+(?:\.\d+)?)\s*/\s*1M",
    "price_out": r"output\s+price:\s*\$\s*(\d+(?:\.\d+)?)\s*/\s*1M",
    "context": r"context\s+window:\s*([\d,]+)\s*tokens?",
}

_FLAGS = re.IGNORECASE

#: Поля-факты разбираются отдельно: у них ответ «да/нет», а не число.
_YES_NO = {
    "tools": r"function\s+calling:\s*(yes|no)",
    "reasoning": r"reasoning\s+model:\s*(yes|no)",
}

#: Модальности задают vision: `image` в списке — True, список без него — False,
#: отсутствие строки — None (не False!).
_MODALITIES = r"modalities:\s*([a-z0-9,\s]+)"

KNOWN_FIELDS: tuple[str, ...] = (
    "general", "coding", "agentic", "time_per_task_min", "cost_per_task_usd",
    "price_in", "price_out", "context", "tools", "vision", "reasoning",
)


@dataclass
class ParseResult:
    status: str                      # 'ok' | 'source_failed'
    fields: dict = field(default_factory=dict)
    notes: list[str] = field(default_factory=list)

    def ok(self) -> bool:
        return self.status == "ok"


def _num(match: re.Match | None, *, integer: bool = False):
    if match is None:
        return None
    raw = match.group(1).replace(",", "")
    try:
        value = float(raw)
    except ValueError:
        return None
    return int(value) if integer else value


def parse_aa_model_page(text: str) -> ParseResult:
    """Разобрать сохранённую страницу модели AA."""
    if not text or not _PAGE_MARKER.search(text):
        return ParseResult(
            status="source_failed",
            notes=["page marker 'Artificial Analysis' not found — layout changed or wrong page"],
        )

    fields: dict = {}
    for name, pattern in _PATTERNS.items():
        integer = name == "context"
        fields[name] = _num(re.search(pattern, text, _FLAGS), integer=integer)

    for name, pattern in _YES_NO.items():
        match = re.search(pattern, text, _FLAGS)
        fields[name] = None if match is None else match.group(1).lower() == "yes"

    modality_match = re.search(_MODALITIES, text, _FLAGS)
    if modality_match is None:
        fields["vision"] = None
    else:
        parts = {p.strip().lower() for p in modality_match.group(1).split(",") if p.strip()}
        parts -= {"and"}
        fields["vision"] = "image" in parts

    notes = []
    if all(fields.get(k) is None for k in ("general", "coding", "agentic")):
        notes.append("no index score on this page — model score is unknown, not zero")
    return ParseResult(status="ok", fields=fields, notes=notes)


def build_record(**kwargs):
    """Импорт по месту, чтобы parsers не тянул records при чистого разбора."""
    from .records import ModelRecord

    return ModelRecord(**kwargs)
