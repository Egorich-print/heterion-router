"""Слой интеллекта Heterion Router (W1/M1): снимок, разбор, импорт.

Пакет намеренно без сети: CI гоняет только фикстуры. Живой CamouFox — отдельная
ops-команда `scrape.py --confirm`.
"""

__all__ = ["aliases", "importer", "parsers", "records", "schema", "snapshot"]
