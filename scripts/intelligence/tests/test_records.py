import datetime as dt
import unittest

from intelligence.records import ModelRecord, RecordError, freshness, is_stale


def make(**over):
    base = dict(
        provider="opencode-free",
        model_id="deepseek-v4.1-flash-free",
        as_of="2026-12-11",
        source="aa",
        source_url="https://artificialanalysis.ai/models/deepseek-v4.1-flash",
        evidence_class="measured",
        confidence="high",
        general=32.0,
    )
    base.update(over)
    return ModelRecord(**base)


class RecordTests(unittest.TestCase):
    def test_snapshot_requires_source_and_date(self):
        with self.assertRaises(RecordError):
            make(source_url="").validate()
        with self.assertRaises(RecordError):
            make(as_of="").validate()
        with self.assertRaises(RecordError):
            make(as_of="11.12.2026").validate()

    def test_measured_requires_http_url(self):
        with self.assertRaises(RecordError):
            make(source_url="synthetic:fixture").validate()

    def test_synthetic_must_be_marked_synthetic(self):
        ok = make(evidence_class="synthetic", source_url="synthetic:fixture/aa")
        ok.validate()  # не бросает
        with self.assertRaises(RecordError):
            make(evidence_class="synthetic",
                 source_url="https://example.invalid/page").validate()

    def test_unknown_score_is_null_not_zero(self):
        rec = make(general=None)
        rec.validate()
        self.assertIsNone(rec.general)

    def test_non_finite_numbers_rejected(self):
        for value in (float("inf"), float("-inf")):
            with self.subTest(value=value), self.assertRaises(RecordError):
                make(time_per_task_min=value).validate()

    def test_score_out_of_bounds_rejected(self):
        with self.assertRaises(RecordError):
            make(general=140).validate()

    def test_free_route_is_tri_state(self):
        for value in (True, False, None):
            make(free_route=value).validate()
        with self.assertRaises(RecordError):
            make(free_route="unknown").validate()

    def test_stale_snapshot_is_marked_and_blocks_paid(self):
        today = dt.date(2026, 12, 11)
        fresh = make(as_of="2026-12-11")
        old = make(as_of="2026-08-01")
        self.assertEqual(freshness(fresh.as_of, today), "fresh")
        self.assertEqual(freshness(old.as_of, today), "stale")
        self.assertTrue(is_stale(old.as_of, today))
        self.assertTrue(fresh.admits("paid", today))
        self.assertFalse(old.admits("paid", today))
        self.assertTrue(old.admits("free", today), "stale may still serve the free pool")

    def test_json_round_trip_keeps_nulls_as_absent(self):
        rec = make(coding=None, tools=True)
        restored = ModelRecord.from_json(rec.to_json())
        self.assertIsNone(restored.coding)
        self.assertIs(restored.tools, True)

    def test_unknown_field_is_rejected(self):
        payload = make().to_json()
        payload["invented"] = 1
        with self.assertRaises(RecordError):
            ModelRecord.from_json(payload)


if __name__ == "__main__":
    unittest.main()
