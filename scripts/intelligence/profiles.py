"""W1: offline measurement evidence and a deterministic remeasurement queue."""

from collections.abc import Mapping
from datetime import date
from itertools import groupby
from statistics import pstdev

VARIANT = ("provider", "model", "version", "effort", "context_band", "protocol")
SCOPE = (*VARIANT, "category", "suite", "source")
FIELDS = (*SCOPE, "family", "date", "task_id", "attempt_id", "outcome")
OUTCOMES = ("pass", "fail", "quota", "unavailable")
MEASURED_SOURCES = ("synthetic", "w1-measured")
_MEASURED = "source IN (" + ", ".join("?" for _ in MEASURED_SOURCES) + ")"
_TABLE = "profile_evidence"
_KEY = ", ".join(SCOPE)
_COLUMNS = ", ".join(f"{field} TEXT NOT NULL" for field in FIELDS)


def scope(record):
    """Evidence/queue key: exact measured variant, category and provenance."""
    return tuple(record[field] for field in SCOPE)


def _nonempty(value):
    return isinstance(value, str) and bool(value.strip())


def _require_measured_source(source):
    if source not in MEASURED_SOURCES:
        raise ValueError("source must be an approved W1 measurement source")


def _values(row):
    if not isinstance(row, Mapping) or row.keys() != set(FIELDS):
        raise ValueError("evidence row must have exactly the W1 fields")
    for field in FIELDS:
        if not _nonempty(row[field]):
            raise ValueError(f"{field} must be a non-empty string")
    if date.fromisoformat(row["date"]).isoformat() != row["date"]:
        raise ValueError("date must be YYYY-MM-DD")
    if row["outcome"] not in OUTCOMES:
        raise ValueError("invalid evidence outcome")
    _require_measured_source(row["source"])
    return tuple(row[field] for field in FIELDS)


def import_rows(conn, rows):
    """Import trusted W1 runner evidence atomically; source labels are not authentication."""
    conn.execute("SAVEPOINT w1_profiles_import")
    try:
        conn.execute(f"""CREATE TABLE IF NOT EXISTS {_TABLE} (
            {_COLUMNS}, PRIMARY KEY ({_KEY}, task_id, attempt_id)
        )""")
        conn.executemany(f"INSERT INTO {_TABLE} VALUES ({', '.join('?' for _ in FIELDS)})",
                         map(_values, rows))
        # ponytail: check the whole pilot table; normalize variants if imports grow.
        if conn.execute(f"""SELECT 1 FROM {_TABLE} WHERE {_MEASURED}
                            GROUP BY {', '.join(VARIANT)}
                            HAVING MIN(family) != MAX(family) LIMIT 1""",
                        MEASURED_SOURCES).fetchone():
            raise ValueError("conflicting family labels for a measured variant")
    except BaseException:
        conn.execute("ROLLBACK TO w1_profiles_import")
        raise
    finally:
        conn.execute("RELEASE w1_profiles_import")


def build_profiles(conn):
    """Return measured scopes only; transport/quota outcomes are not quality evidence."""
    if not conn.execute("SELECT 1 FROM sqlite_master WHERE type='table' AND name=?",
                        (_TABLE,)).fetchone():
        return []
    cursor = conn.cursor()
    cursor.row_factory = None
    rows = cursor.execute(f"""SELECT {_KEY}, family, MAX(date), COUNT(*), SUM(outcome='pass')
        FROM {_TABLE} WHERE {_MEASURED} AND outcome IN ('pass', 'fail')
        GROUP BY {_KEY}, task_id ORDER BY {_KEY}, task_id""", MEASURED_SOURCES)
    profiles = []
    for key, group in groupby(rows, lambda row: row[:len(SCOPE)]):
        tasks = [row[len(SCOPE):] for row in group]
        attempts = sum(task[2] for task in tasks)
        successes = sum(task[3] for task in tasks)
        profiles.append(dict(zip(SCOPE, key), family=tasks[0][0],
                             date=max(task[1] for task in tasks), tasks=len(tasks),
                             attempts=attempts, repeats=attempts - len(tasks),
                             successes=successes, pass_rate=successes / attempts,
                             spread=pstdev(task[3] / task[2] for task in tasks),
                             confidence="low", preliminary=successes > 0))
    return profiles


def register_targets(catalog, compatibility, *, source="synthetic"):
    """Join catalog variants with positive checks per (category, suite)."""
    _require_measured_source(source)
    if not isinstance(compatibility, Mapping):
        raise ValueError("compatibility must be a matrix keyed by variant")
    targets = set()
    for entry in catalog:
        if (not isinstance(entry, Mapping) or entry.keys() != set(VARIANT)
                or not all(_nonempty(entry[field]) for field in VARIANT)):
            raise ValueError("catalog entry must have exactly the W1 variant fields")
        variant = tuple(entry[field] for field in VARIANT)
        checks = compatibility.get(variant, {})
        if not isinstance(checks, Mapping):
            raise ValueError("compatibility checks must be keyed by (category, suite)")
        for pair, result in checks.items():
            if (not isinstance(pair, tuple) or len(pair) != 2 or not all(map(_nonempty, pair))
                    or (result is not None and type(result) is not bool)):
                raise ValueError("invalid compatibility check")
            if result is True:
                targets.add((*variant, *pair, source))
    return [dict(zip(SCOPE, key)) for key in sorted(targets)]


def remeasurement_queue(conn, catalog, compatibility, *, now, source="synthetic",
                        cooldowns=None, unstable=(), hints=()):
    """Plan registered scopes; callers clear cooldown/unstable signals after recheck.

    Hints by variant and category only prioritize already eligible work.
    """
    targets = register_targets(catalog, compatibility, source=source)
    profiles = {scope(profile): profile for profile in build_profiles(conn)}
    cooldowns = cooldowns or {}
    unstable = set(unstable)
    category_end = len(VARIANT) + 1
    hinted = {key[:category_end] for key in hints}
    queue = []
    for key in sorted(map(scope, targets), key=lambda key: (key[:category_end] not in hinted, key)):
        if key in cooldowns:
            if now < cooldowns[key]:
                continue
            reason = "cooldown-ended"
        elif key in unstable:
            reason = "unstable"
        elif key not in profiles:
            reason = "unmeasured"
        elif not profiles[key]["preliminary"]:
            reason = "no-pass"
        else:
            continue
        queue.append(dict(zip(SCOPE, key), reason=reason))
    return queue
