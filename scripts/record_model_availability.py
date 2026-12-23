#!/usr/bin/env python3
"""Seed model_availability from probe.jsonl + v3 summary.json.

Run: scripts/record_model_availability.py [--apply] [--db PATH]
"""
import argparse, json, sqlite3, time
from pathlib import Path

PROBE = Path("target/accept/bench-auto-models-2026-12-15/probe.jsonl")
SUMMARY = Path("target/accept/bench-auto-models-2026-12-15-v3/summary.json")
DB = Path.home() / ".heterion-router/storage.sqlite"

DDL = """CREATE TABLE IF NOT EXISTS model_availability (
    provider TEXT NOT NULL,
    model_id TEXT NOT NULL,
    available INTEGER NOT NULL DEFAULT 1 CHECK (available IN (0, 1)),
    status INTEGER,
    reason TEXT NOT NULL DEFAULT '',
    checked_at TEXT NOT NULL DEFAULT (datetime('now')),
    benchmark_score REAL CHECK (benchmark_score IS NULL OR (benchmark_score >= 0 AND benchmark_score <= 6)),
    benchmark_attempts INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (provider, model_id)
)"""

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--apply", action="store_true")
    ap.add_argument("--db", type=Path, default=DB)
    args = ap.parse_args()
    latest = {}
    for line in PROBE.read_text().splitlines():
        if not line.strip(): continue
        r = json.loads(line)
        latest[(r["provider"], r["model"])] = r
    summary = {}
    if SUMMARY.exists():
        for r in json.loads(SUMMARY.read_text()):
            summary[(r["provider"], r["model"])] = r
    rows = []
    now = time.strftime("%Y-%m-%d %H:%M:%S")
    for (provider, model), probe in sorted(latest.items()):
        status = probe.get("status")
        if status != 200:
            err = (probe.get("error") or "")[:300]
            rows.append((provider, model, 0, status, f"probe: {err}".strip(), now, None, 0))
        elif (provider, model) in summary:
            s = summary[(provider, model)]
            rows.append((provider, model, 1, 200, "ok", now, float(s["avg_score"]), int(s["k"])))
        else:
            rows.append((provider, model, 0, 200, "benchmark: no valid attempt (credits/rate/timeout)", now, None, 0))
    print("rows", len(rows), "available", sum(r[2] for r in rows),
          "with_benchmark", sum(1 for r in rows if r[6] is not None))
    if not args.apply:
        return
    con = sqlite3.connect(args.db)
    try:
        con.execute(DDL)
        con.executemany(
            "INSERT INTO model_availability (provider, model_id, available, status, reason, checked_at, benchmark_score, benchmark_attempts) "
            "VALUES (?,?,?,?,?,?,?,?) ON CONFLICT(provider, model_id) DO UPDATE SET "
            "available=excluded.available, status=excluded.status, reason=excluded.reason, "
            "checked_at=excluded.checked_at, benchmark_score=excluded.benchmark_score, benchmark_attempts=excluded.benchmark_attempts",
            rows,
        )
        con.commit()
    finally:
        con.close()
    print("applied to", args.db)

if __name__ == "__main__":
    main()
