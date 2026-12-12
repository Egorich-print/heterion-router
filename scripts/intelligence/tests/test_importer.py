import sqlite3
import unittest

from intelligence import schema
from intelligence.importer import ImportError_, import_records, latest_scores
from intelligence.records import ModelRecord


def rec(value=32.0, as_of="2026-12-11", evidence="synthetic", **over):
    data = dict(
        provider="opencode-free", model_id="deepseek-v4.1-flash-free",
        as_of=as_of, source="aa",
        source_url="synthetic:fixture/aa" if evidence == "synthetic"
        else "https://artificialanalysis.ai/models/x",
        evidence_class=evidence, confidence="high",
        general=value, coding=None, tools=True, free_route=True,
    )
    data.update(over)
    return ModelRecord(**data)


class ImporterTests(unittest.TestCase):
    def setUp(self):
        self.conn = sqlite3.connect(":memory:")
        schema.init_schema(self.conn)

    def tearDown(self):
        self.conn.close()

    def test_dry_run_writes_nothing(self):
        result = import_records(self.conn, [rec()], allow_synthetic=True, apply=False)
        self.assertFalse(result.applied)
        self.assertEqual(self.conn.execute("SELECT COUNT(*) FROM model_intelligence").fetchone()[0], 0)

    def test_apply_writes_one_row_per_measured_dimension(self):
        result = import_records(self.conn, [rec(general=32.0, coding=28.0)],
                                allow_synthetic=True, apply=True)
        self.assertTrue(result.applied)
        dims = {r[0] for r in self.conn.execute("SELECT dimension FROM model_intelligence")}
        self.assertEqual(dims, {"general", "coding"})
        self.assertEqual(result.rows_inserted, 2)

    def test_model_without_score_keeps_its_facts_with_null_score(self):
        import_records(self.conn, [rec(value=None, context=32000, tools=True)],
                       allow_synthetic=True, apply=True)
        row = self.conn.execute(
            "SELECT dimension, score, context, tools FROM model_intelligence"
        ).fetchone()
        self.assertEqual(row[0], "general")
        self.assertIsNone(row[1], "unknown score must be NULL, not 0")
        self.assertEqual(row[2], 32000)
        self.assertEqual(row[3], 1)

    def test_unknown_facts_stay_null_not_false(self):
        import_records(self.conn, [rec(tools=None, vision=None, reasoning=None, free_route=None)],
                       allow_synthetic=True, apply=True)
        row = self.conn.execute(
            "SELECT tools, vision, reasoning, free_route FROM model_intelligence"
        ).fetchone()
        self.assertEqual(row, (None, None, None, None))

    def test_reimport_is_idempotent(self):
        import_records(self.conn, [rec()], allow_synthetic=True, apply=True)
        again = import_records(self.conn, [rec()], allow_synthetic=True, apply=True)
        self.assertEqual(again.rows_inserted, 0)
        self.assertEqual(again.rows_skipped, 1)

    def test_conflicting_value_rolls_back_everything(self):
        import_records(self.conn, [rec(value=32.0)], allow_synthetic=True, apply=True)
        other = rec(value=50.0, model_id="other-model",
                    source_url="synthetic:fixture/aa2")
        with self.assertRaises(ImportError_):
            import_records(self.conn, [rec(value=33.0), other], allow_synthetic=True, apply=True)
        # ни конфликтная правка, ни вторая запись того же снимка не легли
        self.assertEqual(
            self.conn.execute("SELECT COUNT(*) FROM model_intelligence").fetchone()[0], 1
        )

    def test_synthetic_refused_without_flag(self):
        with self.assertRaises(ImportError_):
            import_records(self.conn, [rec()], apply=False)

    def test_latest_view_picks_newest_as_of(self):
        import_records(self.conn, [rec(value=32.0, as_of="2026-12-10", evidence="measured")],
                       allow_synthetic=True, apply=True)
        import_records(self.conn, [rec(value=41.0, as_of="2026-12-11", evidence="measured")],
                       allow_synthetic=True, apply=True)
        self.assertEqual(
            latest_scores(self.conn, "opencode-free", "deepseek-v4.1-flash-free"),
            {"general": 41.0},
        )

    def test_missing_schema_is_reported(self):
        bare = sqlite3.connect(":memory:")
        try:
            with self.assertRaises(ImportError_) as ctx:
                import_records(bare, [rec()], allow_synthetic=True, apply=True)
            self.assertIn("migrations", str(ctx.exception))
        finally:
            bare.close()


if __name__ == "__main__":
    unittest.main()
