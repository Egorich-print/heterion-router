#!/usr/bin/env python3
"""Карта алиасов: реестровый `provider/model_id` -> slug на AA / имя LMArena.

Карта ведётся руками (§7), поэтому тест обязан ловить два класса ошибок:

* **сирота** — ключ, которого нет в реестре (опечатка или удалённая модель);
* **пробел покрытия** — модель из `coverage_required`, для которой карты нет.

Само наличие модели в реестре не означает, что AA её измеряет: не все
провайдеры публикуют оценки, поэтому `coverage_required` — явный список
моделей, решение по которым принимается по интеллекту, а не весь реестр.
"""

from __future__ import annotations

import json
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
DEFAULT_ALIASES = ROOT / "docs" / "research" / "intelligence" / "aliases.json"
DEFAULT_REGISTRY = ROOT / "crates" / "heterion-router-providers" / "registry.json"


class AliasError(ValueError):
    pass


def load_registry(path: Path | None = None) -> dict[str, set[str]]:
    """provider -> {model_id} из реестра шлюза."""
    data = json.loads((path or DEFAULT_REGISTRY).read_text(encoding="utf-8"))
    if not isinstance(data, list):
        raise AliasError("registry.json must be a list of provider entries")
    registry: dict[str, set[str]] = {}
    for entry in data:
        provider = entry.get("id")
        if not provider:
            raise AliasError("registry entry without id")
        models = entry.get("models") or []
        registry[provider] = {
            m.get("id") if isinstance(m, dict) else m for m in models
        }
    return registry


def split_key(key: str) -> tuple[str, str]:
    """`provider/model_id` -> пара. Модельный id может содержать `/`
    (mixlayer `qwen/qwen3.5-4b-free`, cloudflare `@cf/...`)."""
    if "/" not in key:
        raise AliasError(f"alias key must be 'provider/model_id', got {key!r}")
    provider, model_id = key.split("/", 1)
    if not provider or not model_id:
        raise AliasError(f"alias key must be 'provider/model_id', got {key!r}")
    return provider, model_id


class AliasMap:
    def __init__(self, data: dict):
        self.data = data
        self.aa: dict[tuple[str, str], str] = {
            split_key(k): v for k, v in (data.get("aa") or {}).items()
        }
        self.lmarena: dict[tuple[str, str], str] = {
            split_key(k): v for k, v in (data.get("lmarena") or {}).items()
        }
        self.coverage_required: list[str] = list(data.get("coverage_required") or [])

    @classmethod
    def load(cls, path: Path | None = None) -> "AliasMap":
        raw = json.loads((path or DEFAULT_ALIASES).read_text(encoding="utf-8"))
        return cls(raw)

    def resolve_aa(self, provider: str, model_id: str) -> str | None:
        return self.aa.get((provider, model_id))

    def orphans(self, registry: dict[str, set[str]]) -> list[str]:
        return [
            f"{p}/{m}"
            for (p, m) in list(self.aa) + list(self.lmarena)
            if p not in registry or m not in registry[p]
        ]

    def coverage_gaps(self) -> list[str]:
        return [
            key for key in self.coverage_required
            if split_key(key) not in self.aa
        ]
