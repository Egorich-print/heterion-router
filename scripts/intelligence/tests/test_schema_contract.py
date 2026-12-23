import re
import sqlite3
import unittest
from pathlib import Path

from intelligence import schema

MIGRATE_RS = (Path(__file__).resolve().parents[3]
              / "crates" / "heterion-router-db" / "src" / "migrate.rs")

_COLUMN_RE = re.compile(r"^\s+([a-z_]+)\s+(TEXT|INTEGER|REAL)\b", re.MULTILINE)


def migration_columns(markdown: str) -> tuple[str, ...]:
    block = markdown[markdown.index("CREATE TABLE IF NOT EXISTS model_intelligence ("):]
    block = block[: block.index("\n            );")]
    return tuple(m.group(1) for m in _COLUMN_RE.finditer(block))


class SchemaContractTests(unittest.TestCase):
    """Сопряжение Python-импортёра с миграцией 006 (schema-агент)."""

    def setUp(self):
        self.conn = sqlite3.connect(":memory:")
        schema.init_schema(self.conn)

    def tearDown(self):
        self.conn.close()

    def _columns(self, table):
        return tuple(row[1] for row in self.conn.execute(f"PRAGMA table_info({table})"))

    def test_python_schema_matches_rust_migration(self):
        if not MIGRATE_RS.exists():  # pragma: no cover
            self.skipTest("migrate.rs not present")
        rust = migration_columns(MIGRATE_RS.read_text(encoding="utf-8"))
        self.assertEqual(self._columns("model_intelligence"), rust)

    def test_every_column_we_insert_exists_in_the_migration(self):
        if not MIGRATE_RS.exists():  # pragma: no cover
            self.skipTest("migrate.rs not present")
        rust = set(migration_columns(MIGRATE_RS.read_text(encoding="utf-8")))
        missing = [c for c in schema.SCORE_COLUMNS if c not in rust]
        self.assertEqual(missing, [], f"importer would write unknown columns: {missing}")

    def test_unique_key_is_the_snapshot_key(self):
        unique = [r[1] for r in self.conn.execute("PRAGMA index_list(model_intelligence)")
                  if r[2]]
        self.assertTrue(unique, "a UNIQUE constraint on the snapshot key is required")
        columns = [r[2] for r in self.conn.execute(
            f"PRAGMA index_info({unique[0]})")]
        self.assertEqual(columns, ["provider", "model_id", "dimension", "as_of", "source"])

    def test_no_duplicate_identity_index(self):
        indexes = {r[1] for r in self.conn.execute("PRAGMA index_list(model_intelligence)")}
        self.assertNotIn("idx_model_intelligence_identity", indexes)

    def test_dimension_check_rejects_unknown(self):
        with self.assertRaises(sqlite3.IntegrityError):
            self.conn.execute(
                "INSERT INTO model_intelligence (provider, model_id, dimension, as_of,"
                " source, source_url) VALUES ('p','m','charisma','2026-12-11','aa','synthetic:x')"
            )

    def test_score_check_rejects_out_of_range(self):
        with self.assertRaises(sqlite3.IntegrityError):
            self.conn.execute(
                "INSERT INTO model_intelligence (provider, model_id, dimension, score,"
                " as_of, source, source_url) VALUES ('p','m','general',101,'2026-12-11','aa','synthetic:x')"
            )

    def test_latest_view_exists(self):
        self.assertIn(schema.LATEST_VIEW, schema.table_names(self.conn))


if __name__ == "__main__":
    unittest.main()
