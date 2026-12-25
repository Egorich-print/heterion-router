#!/usr/bin/env python3
import contextlib
import io
import json
import sqlite3
import tempfile
import unittest
from pathlib import Path

from prune_registry import CURATED, PruneError, build_patch, read_evidence, digest, atomic_replace, main

NOW = 2_000_000_000


class PruneRegistryTests(unittest.TestCase):
    def db(self, path):
        conn = sqlite3.connect(path)
        conn.executescript("""
            CREATE TABLE provider_catalog (
                provider TEXT, connection_id TEXT, model_id TEXT,
                misses INTEGER, stale_at TEXT, admitted INTEGER,
                observed_unix INTEGER, first_seen_unix INTEGER
            );
            CREATE TABLE call_logs (
                provider TEXT, model TEXT, status INTEGER, timestamp TEXT
            );
        """)
        return conn

    def test_requires_two_misses_and_old_success_or_first_seen(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "db.sqlite"
            conn = self.db(path)
            old = NOW - 8 * 86400
            conn.execute("INSERT INTO provider_catalog VALUES(?,?,?,?,?,?,?,?)",
                         ("p", "c", "one", 1, "2033-01-01 00:00:00", 1, old, old))
            conn.execute("INSERT INTO provider_catalog VALUES(?,?,?,?,?,?,?,?)",
                         ("p", "c", "two", 2, "2033-01-01 00:00:00", 1, old, old))
            conn.execute("INSERT INTO provider_catalog VALUES(?,?,?,?,?,?,?,?)",
                         ("p", "c", "recent", 2, "2033-01-01 00:00:00", 1, old, NOW-100))
            conn.commit(); conn.close()
            _, stale, evidence = read_evidence(path, NOW)
            self.assertEqual(stale, {("p", "two")})
            self.assertIn("misses=2", evidence[("p", "two")][0])

    def test_recent_stale_marker_does_not_restart_success_retention(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "db.sqlite"
            conn = self.db(path)
            old = NOW - 8 * 86400
            conn.execute("INSERT INTO provider_catalog VALUES(?,?,?,?,?,?,?,?)",
                         ("p", "c", "eligible", 2, "2033-05-17 00:00:00", 1, old, old))
            conn.commit(); conn.close()
            _, stale, _evidence = read_evidence(path, NOW)
            self.assertIn(("p", "eligible"), stale)

    def test_fresh_connection_protects_model_and_fresh_addition(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "db.sqlite"
            conn = self.db(path)
            old = NOW - 8 * 86400
            conn.execute("INSERT INTO provider_catalog VALUES(?,?,?,?,?,?,?,?)",
                         ("p", "old", "keep", 2, "2033-01-01 00:00:00", 1, old, old))
            conn.execute("INSERT INTO provider_catalog VALUES(?,?,?,?,?,?,?,?)",
                         ("p", "new", "keep", 0, None, 1, NOW-10, NOW-10))
            conn.execute("INSERT INTO provider_catalog VALUES(?,?,?,?,?,?,?,?)",
                         ("p", "new", "add-me", 0, None, 1, NOW-10, NOW-10))
            conn.commit(); conn.close()
            fresh, stale, _evidence = read_evidence(path, NOW)
            self.assertIn(("p", "add-me"), fresh)
            self.assertNotIn(("p", "keep"), stale)

    def test_dry_plan_preserves_curated_manual_and_codex(self):
        curated_provider, curated_model = next(iter(CURATED))
        registry = [
            {"id": curated_provider, "format": "openai", "models": [{"id": curated_model}]},
            {"id": "p", "format": "openai", "models": [{"id": "drop"}, {"id": "manual"}]},
            {"id": "codex", "format": "codex", "models": [{"id": "untouch"}]},
        ]
        stale = {("p", "drop"), ("p", "manual"), ("codex", "untouch"),
                 (curated_provider, curated_model)}
        plan = build_patch(registry, set(), stale, {("p", "manual")}, NOW)
        got = {p["id"]: {m["id"] for m in p["models"]} for p in plan["registry"]}
        self.assertIn(curated_model, got[curated_provider])
        self.assertEqual(got["p"], {"manual"})
        self.assertEqual(got["codex"], {"untouch"})
        self.assertTrue(all(isinstance(change, dict) for change in plan["changes"]))

    def test_new_provider_and_ambiguous_format_rejected(self):
        with self.assertRaises(PruneError):
            build_patch([], {("unknown", "m")}, set(), set(), NOW)
        with self.assertRaises(PruneError):
            build_patch([{"id": "p", "models": []}], {("p", "m")}, set(), set(), NOW)

    def test_apply_writer_makes_backup_and_replaces_atomically(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "registry.json"
            path.write_bytes(b"old")
            backup = atomic_replace(path, b"new")
            self.assertEqual(path.read_bytes(), b"new")
            self.assertEqual(backup.read_bytes(), b"old")

    def cli_fixture(self, tmp):
        registry = Path(tmp) / "registry.json"
        db = Path(tmp) / "catalog.sqlite"
        registry.write_bytes(b"[{\"id\": \"p\", \"format\": \"openai\", \"models\": [{\"id\": \"old\"}]}]\n")
        conn = self.db(db)
        old = NOW - 8 * 86400
        conn.execute("INSERT INTO provider_catalog VALUES(?,?,?,?,?,?,?,?)",
                     ("p", "c", "old", 2, "2033-01-01 00:00:00", 1, old, old))
        conn.commit(); conn.close()
        return registry, db

    def run_cli(self, *args):
        with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
            return main([str(arg) for arg in args])

    def test_dry_run_patch_is_exclusive_and_never_overwrites_registry_alias(self):
        with tempfile.TemporaryDirectory() as tmp:
            registry, db = self.cli_fixture(tmp)
            original = registry.read_bytes()
            self.assertEqual(self.run_cli("--registry", registry, "--db", db,
                                          "--patch", registry, "--now", NOW), 2)
            self.assertEqual(registry.read_bytes(), original)
            self.assertEqual(self.run_cli("--registry", registry, "--db", db,
                                          "--patch", db, "--now", NOW), 2)
            self.assertTrue(db.exists())
            alias = Path(tmp) / "registry-hardlink.json"
            alias.hardlink_to(registry)
            self.assertEqual(self.run_cli("--registry", registry, "--db", db,
                                          "--patch", alias, "--now", NOW), 2)
            self.assertEqual(registry.read_bytes(), original)
            patch = Path(tmp) / "patch.json"
            patch.write_text("existing")
            self.assertEqual(self.run_cli("--registry", registry, "--db", db,
                                          "--patch", patch, "--now", NOW), 2)
            self.assertEqual(patch.read_text(), "existing")
            self.assertEqual(registry.read_bytes(), original)

    def test_apply_rejects_registry_changed_since_review_without_writing(self):
        with tempfile.TemporaryDirectory() as tmp:
            registry, db = self.cli_fixture(tmp)
            patch = Path(tmp) / "patch.json"
            self.assertEqual(self.run_cli("--registry", registry, "--db", db,
                                          "--patch", patch, "--now", NOW), 0)
            reviewed = json.loads(patch.read_bytes())
            reviewed["registry_digest"] = digest(registry.read_bytes())
            patch.write_text(json.dumps(reviewed, ensure_ascii=False, indent=2, sort_keys=True) + "\n")
            reviewed_digest = digest(patch.read_bytes())
            registry.write_bytes(registry.read_bytes() + b" ")
            changed = registry.read_bytes()
            self.assertEqual(self.run_cli("--apply", "--registry", registry, "--db", db,
                                          "--patch", patch, "--reviewed-digest", reviewed_digest), 2)
            self.assertEqual(registry.read_bytes(), changed)
            self.assertEqual(list(Path(tmp).glob("*.bak")), [])

    def test_apply_roundtrip_and_noop_do_not_write_registry_or_backup(self):
        with tempfile.TemporaryDirectory() as tmp:
            registry, db = self.cli_fixture(tmp)
            original = registry.read_bytes()
            patch = Path(tmp) / "patch.json"
            self.assertEqual(self.run_cli("--registry", registry, "--db", db,
                                          "--patch", patch, "--now", NOW), 0)
            reviewed_digest = digest(patch.read_bytes())
            self.assertEqual(self.run_cli("--apply", "--registry", registry, "--db", db,
                                          "--patch", patch, "--reviewed-digest", reviewed_digest), 0)
            expected = (json.dumps([{"id": "p", "format": "openai", "models": []}],
                                   ensure_ascii=False, indent=2) + "\n").encode()
            self.assertEqual(registry.read_bytes(), expected)
            backup = list(Path(tmp).glob("registry.json.*.bak"))
            self.assertEqual(len(backup), 1)
            after_apply = registry.read_bytes()
            patch.unlink()
            self.assertEqual(self.run_cli("--registry", registry, "--db", db,
                                          "--patch", patch, "--now", NOW), 0)
            self.assertEqual(self.run_cli("--apply", "--registry", registry, "--db", db,
                                          "--patch", patch, "--reviewed-digest", digest(patch.read_bytes())), 0)
            self.assertEqual(registry.read_bytes(), after_apply)
            self.assertEqual(list(Path(tmp).glob("registry.json.*.bak")), backup)
            self.assertNotEqual(original, after_apply)

    def test_noop_apply_preserves_original_format_and_creates_no_backup(self):
        with tempfile.TemporaryDirectory() as tmp:
            registry, db = self.cli_fixture(tmp)
            conn = sqlite3.connect(db)
            conn.execute("DELETE FROM provider_catalog")
            conn.commit(); conn.close()
            original = registry.read_bytes()
            patch = Path(tmp) / "patch.json"
            self.assertEqual(self.run_cli("--registry", registry, "--db", db,
                                          "--patch", patch, "--now", NOW), 0)
            self.assertEqual(self.run_cli("--apply", "--registry", registry, "--db", db,
                                          "--patch", patch, "--reviewed-digest", digest(patch.read_bytes())), 0)
            self.assertEqual(registry.read_bytes(), original)
            self.assertEqual(list(Path(tmp).glob("registry.json.*.bak")), [])

    def test_digest_is_sha256_of_exact_patch_bytes(self):
        self.assertEqual(len(digest(b"fixture")), 64)


if __name__ == "__main__":
    unittest.main()
