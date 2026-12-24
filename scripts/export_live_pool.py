#!/usr/bin/env python3
"""Экспорт живого каталога для Rust-replay B0/B1.

Источник: model_intelligence_latest (живая evidence-база шлюза, storage.sqlite).
Фильтр: aa_slug IS NOT NULL AND score IS NOT NULL (есть измеренная AA-оценка).
Дедупликация: (provider, model_id) -> максимум score.
Вывод: live_pool.tsv (model_id, provider, aa_slug, score, reasoning, tools, vision, context, free_route).
"""
import sqlite3, os, sys

db = os.path.expanduser("~/.heterion-router/storage.sqlite")
out = os.path.join(os.path.dirname(__file__), "..", "docs", "research", "auto-routing-mcode", "run-2026-12-23", "live_pool.tsv")
con = sqlite3.connect(db)
cur = con.cursor()
cur.execute("""
    SELECT model_id, provider, aa_slug, score, reasoning, tools, vision, context, free_route
    FROM model_intelligence_latest
    WHERE aa_slug IS NOT NULL AND score IS NOT NULL
""")
best = {}
for model_id, provider, slug, score, reasoning, tools, vision, context, free in cur.fetchall():
    key = (provider, model_id)
    if key not in best or (score or 0) > (best[key][3] or 0):
        best[key] = (model_id, provider, slug, score, reasoning, tools, vision, context, free)
with open(out, "w") as f:
    f.write("model_id\tprovider\taa_slug\tscore\treasoning\ttools\tvision\tcontext\tfree_route\n")
    for (model_id, provider, slug, score, reasoning, tools, vision, context, free) in sorted(best.values(), key=lambda r: (-(r[3] or 0), r[1], r[0])):
        f.write(f"{model_id}\t{provider}\t{slug}\t{score}\t{1 if reasoning else 0}\t{1 if tools else 0}\t{1 if vision else 0}\t{context or ''}\t{1 if free else 0}\n")
print(f"rows: {len(best)} -> {out}")
