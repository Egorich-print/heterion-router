#!/usr/bin/env python3
"""Prepare a reviewed, offline registry diff from provider_catalog evidence.

No network access and no implicit writes: apply requires the exact digest of
this generated patch and an unchanged registry. SQLite is always opened read-only.
"""
from __future__ import annotations

import argparse
import difflib
import hashlib
import json
import os
import calendar
import sqlite3
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
REGISTRY = ROOT / "crates/heterion-router-providers/registry.json"
DB = Path.home() / ".heterion-router" / "heterion-router.db"
CURATED = {
    ("gemini", "gemini-3-flash-preview"), ("agentrouter", "gpt-5.6-sol"),
    ("agentrouter", "gpt-6.1-sol"), ("mistral", "codestral-latest"),
    ("gemini", "gemma-4-26b-a4b-it"), ("gemini", "gemini-3.5-flash-lite"),
    ("gemini", "gemini-3.1-flash-lite"),
}
TTL = 7 * 86400


class PruneError(ValueError):
    pass


def digest(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def load_json(path: Path):
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except (OSError, UnicodeError, json.JSONDecodeError) as exc:
        raise PruneError(f"cannot read valid JSON at {path}: {exc}") from exc


def read_evidence(path: Path, now: int) -> tuple[set[tuple[str, str]], set[tuple[str, str]], dict]:
    """Return proven fresh admissions and proven stale entries, conservatively."""
    uri = path.resolve().as_uri() + "?mode=ro"
    try:
        conn = sqlite3.connect(uri, uri=True)
        cols = {row[1] for row in conn.execute("PRAGMA table_info(provider_catalog)")}
        required = {"provider", "model_id", "misses", "stale_at", "admitted",
                    "observed_unix", "first_seen_unix", "connection_id"}
        if not required <= cols:
            raise PruneError("provider_catalog lacks required ADR-034 evidence columns")
        rows = list(conn.execute(
            "SELECT provider, model_id, misses, stale_at, admitted, observed_unix, "
            "first_seen_unix, connection_id FROM provider_catalog"
        ))
        logcols = {row[1] for row in conn.execute("PRAGMA table_info(call_logs)")}
        if not {"provider", "model", "status", "timestamp"} <= logcols:
            raise PruneError("call_logs lacks success evidence columns")
        successes = {(p, m): ts for p, m, ts in conn.execute(
            "SELECT provider, model, MAX(CAST(strftime('%s', timestamp) AS INTEGER)) FROM call_logs "
            "WHERE status=200 GROUP BY provider, model"
        ) if ts is not None}
    except sqlite3.Error as exc:
        raise PruneError(f"cannot read catalog evidence: {exc}") from exc
    finally:
        if 'conn' in locals():
            conn.close()

    groups: dict[tuple[str, str], list[tuple]] = {}
    for row in rows:
        groups.setdefault((row[0], row[1]), []).append(row)
    fresh, stale = set(), set()
    evidence = {}
    cutoff = now - TTL
    for key, entries in groups.items():
        # Every connection must agree. Any live/admitted row preserves the model.
        if any(row[3] is None and row[4] == 1 for row in entries):
            if any(row[3] is None and row[4] == 1 and row[5] > cutoff for row in entries):
                fresh.add(key)
                evidence[key] = [f"connection={row[1]} admitted=1 observed_unix={row[5]}" for row in entries if row[3] is None and row[4] == 1 and row[5] > cutoff]
            continue
        # Any uncertain connection protects the entry. At least one row must
        # have two authoritative misses and stale_at; no single miss is enough.
        if any(row[2] < 2 or not row[3] or row[6] <= 0 for row in entries):
            continue
        stale_at = []
        for row in entries:
            try:
                stale_at.append(calendar.timegm(time.strptime(row[3], "%Y-%m-%d %H:%M:%S")))
            except (TypeError, ValueError, OverflowError):
                stale_at = []
                break
        if not stale_at:
            continue
        last_success = successes.get(key)
        basis = last_success if last_success is not None else min(row[6] for row in entries)
        if basis > 0 and basis <= cutoff:
            stale.add(key)
            evidence[key] = [f"connection={row[1]} misses={row[2]} stale_at={row[3]} first_seen_unix={row[6]} success_unix={last_success or 'none'}" for row in entries]
    # Freshness and removal are exclusive; a current observation wins.
    stale -= fresh
    return fresh, stale, evidence


def build_patch(registry: list, fresh: set, stale: set, protected: set, now: int, evidence=None) -> dict:
    evidence = evidence or {}
    if not isinstance(registry, list):
        raise PruneError("registry root must be a list")
    for entry in registry:
        if not isinstance(entry, dict) or not isinstance(entry.get("id"), str):
            raise PruneError("registry contains an ambiguous provider entry")
    result = json.loads(json.dumps(registry))
    changes = []
    for entry in result:
        provider = entry["id"]
        models = entry.get("models")
        if not isinstance(models, list):
            raise PruneError(f"{provider}: models must be a list")
        kept = []
        for model in models:
            model_id = model.get("id") if isinstance(model, dict) else model
            if not isinstance(model_id, str) or not model_id:
                raise PruneError(f"{provider}: ambiguous model record")
            key = (provider, model_id)
            if (provider == "codex" or model_id.lower().startswith("codex/") or
                    key in protected or key in CURATED or key not in stale):
                kept.append(model)
            else:
                changes.append({"action": "remove", "provider": provider, "model": model_id, "reason": "ADR-034 retention", "evidence": evidence.get(key, [])})
        entry["models"] = kept

    for provider, model_id in sorted(fresh):
        entry = next((p for p in result if p["id"] == provider), None)
        if entry is None:
            raise PruneError(f"cannot add {provider}/{model_id}: provider is not in registry")
        if provider == "codex" or (provider, model_id) in protected or model_id.lower().startswith("codex/"):
            continue
        ids = {m.get("id") if isinstance(m, dict) else m for m in entry["models"]}
        if model_id not in ids:
            # Listing proves the ID; inherited provider format is explicit in the registry.
            if not entry.get("format"):
                raise PruneError(f"cannot add {provider}/{model_id}: provider format is ambiguous")
            entry["models"].append({"id": model_id, "target_format": None})
            changes.append({"action": "add", "provider": provider, "model": model_id, "reason": "fresh admitted provider_catalog observation", "evidence": evidence.get((provider, model_id), [])})
    patch = {"format": 1, "generated_at_unix": now, "changes": changes, "registry": result}
    return patch


def unified(before: bytes, after: bytes, name: str) -> str:
    return "".join(difflib.unified_diff(
        before.decode("utf-8").splitlines(keepends=True),
        after.decode("utf-8").splitlines(keepends=True),
        fromfile=name, tofile=name + " (reviewed)",
    ))


def atomic_replace(path: Path, payload: bytes) -> Path:
    backup = path.with_name(path.name + "." + time.strftime("%Y%m%d%H%M%S") + ".bak")
    if backup.exists():
        raise PruneError(f"backup already exists: {backup}")
    temp = None
    try:
        with path.open("rb") as src, backup.open("xb") as dst:
            dst.write(src.read())
            dst.flush()
            os.fsync(dst.fileno())
        fd, tempname = tempfile.mkstemp(prefix=path.name + ".", dir=path.parent)
        temp = Path(tempname)
        with os.fdopen(fd, "wb") as out:
            out.write(payload)
            out.flush()
            os.fsync(out.fileno())
        os.replace(temp, path)
    except OSError as exc:
        if temp is not None:
            temp.unlink(missing_ok=True)
        if backup.exists() and path.exists() and path.read_bytes() == payload:
            pass
        raise PruneError(f"atomic registry update failed (backup: {backup}): {exc}") from exc
    return backup


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--registry", type=Path, default=REGISTRY)
    parser.add_argument("--db", type=Path, default=DB)
    parser.add_argument("--protect", action="append", default=[], metavar="PROVIDER/MODEL")
    parser.add_argument("--now", type=int, default=None, help=argparse.SUPPRESS)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--dry-run", action="store_true", help="print deterministic review diff (default)")
    mode.add_argument("--apply", action="store_true", help="apply an independently reviewed patch")
    parser.add_argument("--patch", type=Path, help="patch JSON produced by this tool for review")
    parser.add_argument("--reviewed-digest", help="SHA-256 of exact --patch bytes, confirmed after review")
    args = parser.parse_args(argv)
    try:
        now = args.now if args.now is not None else int(time.time())
        original = args.registry.read_bytes()
        registry = json.loads(original)
        protected = set()
        for value in args.protect:
            if "/" not in value or not all(value.split("/", 1)):
                raise PruneError(f"invalid --protect key: {value!r}")
            protected.add(tuple(value.split("/", 1)))
        supplied = None
        if args.apply:
            if not args.patch or not args.reviewed_digest:
                raise PruneError("--apply requires --patch and --reviewed-digest")
            supplied = args.patch.read_bytes()
            if digest(supplied) != args.reviewed_digest:
                raise PruneError("reviewed digest does not match patch bytes")
            reviewed = json.loads(supplied)
            if reviewed.get("format") != 1 or not isinstance(reviewed.get("generated_at_unix"), int):
                raise PruneError("reviewed patch has an invalid format or review timestamp")
            if reviewed.get("registry_digest") != digest(original):
                raise PruneError("registry changed since patch review; regenerate and review")
            now = reviewed["generated_at_unix"]
        fresh, stale, evidence = read_evidence(args.db, now)
        plan = build_patch(registry, fresh, stale, protected, now, evidence)
        plan["registry_digest"] = digest(original)
        patch_bytes = (json.dumps(plan, ensure_ascii=False, indent=2, sort_keys=True) + "\n").encode()
        after = (json.dumps(plan["registry"], ensure_ascii=False, indent=2) + "\n").encode()
        diff = unified(original, after, args.registry.name)
        patch_digest = digest(patch_bytes)
        if args.apply:
            if supplied != patch_bytes:
                raise PruneError("reviewed patch differs from current evidence/registry; regenerate and review")
            if not plan["changes"]:
                print(f"No registry changes; reviewed patch {patch_digest} not applied")
            else:
                if digest(args.registry.read_bytes()) != reviewed["registry_digest"]:
                    raise PruneError("registry changed during apply; no changes applied")
                backup = atomic_replace(args.registry, after)
                print(f"Applied reviewed patch {patch_digest}; backup: {backup}")
        else:
            if args.patch:
                try:
                    if (args.patch.exists() and
                            (os.path.samefile(args.patch, args.registry) or os.path.samefile(args.patch, args.db))):
                        raise PruneError("--patch must not alias --registry or --db")
                    with args.patch.open("xb") as patch_file:
                        patch_file.write(patch_bytes)
                except FileExistsError as exc:
                    raise PruneError(f"patch already exists: {args.patch}") from exc
            print(f"Patch SHA-256: {patch_digest}")
            if args.patch:
                print(f"Patch JSON: {args.patch}")
            print("Changes:")
            for change in plan["changes"]:
                print(f"  {change['action']} {change['provider']}/{change['model']} — {change['reason']}")
                for fact in change["evidence"]:
                    print(f"    evidence: {fact}")
            print("Review diff:")
            print(diff, end="" if diff.endswith("\n") or not diff else "\n")
            print("\nTo apply: independently review the patch, then rerun with --apply --patch PATH --reviewed-digest " + patch_digest)
        return 0
    except (OSError, json.JSONDecodeError, PruneError) as exc:
        print(f"prune_registry: {exc}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
