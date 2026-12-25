import sqlite3
import unittest

from scripts.intelligence.profiles import (
    build_profiles, import_rows, remeasurement_queue, scope,
)


def row(**changes):
    return dict({
        "provider": "mock-a", "model": "model", "version": "v1",
        "effort": "low", "context_band": "8k", "protocol": "json",
        "family": "family", "category": "coding", "suite": "suite-v1",
        "source": "synthetic", "date": "2026-12-17", "task_id": "task-1",
        "attempt_id": "attempt-1", "outcome": "pass",
    }, **changes)


def catalog_entry(**changes):
    fields = ("provider", "model", "version", "effort", "context_band", "protocol")
    return {field: row(**changes)[field] for field in fields}


def matrix_key(entry):
    return tuple(entry.values())


class ProfilesTests(unittest.TestCase):
    def setUp(self):
        self.conn = sqlite3.connect(":memory:")
        self.addCleanup(self.conn.close)

    def test_import_rejects_bad_batches_without_leaving_schema_or_rows(self):
        missing = row()
        del missing["family"]
        for bad in (missing, row(prompt="body"), row(model=4), row(task_id=" "),
                    row(date="2026-02-29"), row(date="20261217"),
                    row(date="2026-12-17T00:00:00Z"), row(outcome="429")):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                import_rows(self.conn, iter((row(), bad)))
            self.assertEqual(self.conn.execute("SELECT name FROM sqlite_master").fetchall(), [])

    def test_non_measured_source_rejects_entire_batch(self):
        for source in ("external-rating", "historical", "synthetic:unverified", "unknown"):
            conn = sqlite3.connect(":memory:")
            self.addCleanup(conn.close)
            with self.subTest(source=source):
                with self.assertRaises(ValueError):
                    import_rows(conn, [row(), row(source=source, category="ocr")])
                self.assertEqual(build_profiles(conn), [])
                self.assertEqual(conn.execute("SELECT name FROM sqlite_master").fetchall(), [])

    def test_legacy_external_pass_is_not_a_measurement(self):
        import_rows(self.conn, [row(category="ocr")])
        self.conn.execute("UPDATE profile_evidence SET source='external-rating', family='external'")
        self.assertEqual(build_profiles(self.conn), [])
        import_rows(self.conn, [row(outcome="fail")])
        self.assertEqual([(p["category"], p["preliminary"]) for p in build_profiles(self.conn)],
                         [("coding", False)])

    def test_duplicate_attempt_rolls_back_batch_not_caller_transaction(self):
        with sqlite3.connect(":memory:", isolation_level=None) as conn:
            self.addCleanup(conn.close)
            import_rows(conn, [row()])
            with self.assertRaises(sqlite3.IntegrityError):
                import_rows(conn, [row(task_id="task-2"), row(outcome="fail")])
            self.assertEqual(build_profiles(conn)[0]["tasks"], 1)
            conn.execute("BEGIN")
            import_rows(conn, [row(task_id="task-3")])
            with self.assertRaises(sqlite3.IntegrityError):
                import_rows(conn, [row(task_id="task-4"), row()])
            self.assertEqual(build_profiles(conn)[0]["tasks"], 2)
            conn.rollback()
            self.assertEqual(build_profiles(conn)[0]["tasks"], 1)

    def test_variant_has_one_family_even_across_categories(self):
        import_rows(self.conn, [row()])
        with self.assertRaises(ValueError):
            import_rows(self.conn, [row(category="ocr", family="other-family")])
        self.assertEqual([profile["category"] for profile in build_profiles(self.conn)], ["coding"])

    def test_profile_counts_distinct_tasks_and_valid_repeats(self):
        self.assertEqual(build_profiles(self.conn), [])
        import_rows(self.conn, [row(), row(attempt_id="attempt-2", outcome="fail"),
                               row(task_id="task-2", date="2026-12-18"),
                               row(attempt_id="attempt-3", date="2026-12-19", outcome="quota"),
                               row(category="ocr", outcome="unavailable"),
                               row(category="math", outcome="fail")])
        coding, math = build_profiles(self.conn)
        self.assertEqual({key: coding[key] for key in (
            "category", "family", "suite", "source", "date", "tasks", "attempts",
            "repeats", "successes", "spread", "confidence", "preliminary",
        )}, dict(category="coding", family="family", suite="suite-v1", source="synthetic",
                 date="2026-12-18", tasks=2, attempts=3, repeats=1, successes=2,
                 spread=0.25, confidence="low", preliminary=True))
        self.assertAlmostEqual(coding["pass_rate"], 2 / 3)
        self.assertEqual(math["pass_rate"], 0)
        self.assertFalse(math["preliminary"])

    def test_every_variant_dimension_category_and_provenance_stay_separate(self):
        alternatives = dict(provider="mock-b", model="other", version="v2",
                            effort="high", context_band="32k", protocol="stream",
                            category="ocr", suite="suite-v2", source="w1-measured")
        import_rows(self.conn, [row(), *(row(outcome="fail", **{key: value})
                                        for key, value in alternatives.items())])
        profiles = {scope(profile): profile for profile in build_profiles(self.conn)}
        self.assertEqual(len(profiles), 1 + len(alternatives))
        self.assertTrue(profiles[scope(row())]["preliminary"])
        for key, value in alternatives.items():
            self.assertEqual(profiles[scope(row(**{key: value}))]["successes"], 0)

    def test_queue_rejects_old_unchecked_target_list(self):
        with self.assertRaises(TypeError):
            remeasurement_queue(self.conn, [row(category="ocr")], now=0)

    def test_queue_registers_niches_only_after_positive_compatibility(self):
        v1, v2 = catalog_entry(), catalog_entry(version="v2")
        absent = catalog_entry(provider="absent")
        no_probe = catalog_entry(protocol="stream")
        matrix = {
            matrix_key(v1): {("ocr", "suite-v1"): True, ("coding", "suite-v1"): True,
                             ("math", "suite-v1"): True, ("audio", "suite-v1"): None},
            matrix_key(v2): {("ocr", "suite-v1"): False, ("coding", "suite-v1"): True,
                             ("ocr", "suite-v2"): True},
            matrix_key(absent): {("ocr", "suite-v1"): True},
        }
        import_rows(self.conn, [row(), row(category="math", outcome="fail"),
                               row(category="ocr", outcome="quota")])
        external_hint = row(category="ocr", suite="legacy", source="external-rating")
        expected = [(scope(row(category="ocr")), "unmeasured"),
                    (scope(row(category="math")), "no-pass"),
                    (scope(row(version="v2")), "unmeasured"),
                    (scope(row(version="v2", category="ocr", suite="suite-v2")), "unmeasured")]
        catalog = [v2, no_probe, v1, v2]
        for order in (catalog, reversed(catalog)):
            queue = remeasurement_queue(self.conn, order, matrix, now=0,
                                        hints={scope(external_hint), scope(row(category="audio")),
                                               scope(row(provider="absent", category="ocr"))})
            self.assertEqual([(scope(item), item["reason"]) for item in queue], expected)

    def test_registration_rejects_truthy_non_boolean_and_external_source(self):
        v1 = catalog_entry()
        for value in (1, "pass"):
            with self.subTest(value=value), self.assertRaisesRegex(ValueError, "compatibility"):
                remeasurement_queue(self.conn, [v1], {matrix_key(v1): {("ocr", "suite-v1"): value}},
                                    now=0)
        with self.assertRaisesRegex(ValueError, "source"):
            remeasurement_queue(self.conn, [v1], {matrix_key(v1): {("ocr", "suite-v1"): True}},
                                now=0, source="external-rating")

    def test_queue_defers_cooldown_and_rechecks_only_affected_scope(self):
        coding, ocr, math = row(), row(category="ocr"), row(category="math")
        v1 = catalog_entry()
        matrix = {matrix_key(v1): {(r["category"], r["suite"]): True for r in (coding, ocr, math)}}
        import_rows(self.conn, [coding, ocr, math, row(category="ocr", outcome="unavailable",
                                                      attempt_id="attempt-2")])
        cooldowns = {scope(ocr): 20}
        unstable = {scope(coding)}
        for now, expected in (
            (19, {scope(coding): "unstable"}),
            (20, {scope(coding): "unstable", scope(ocr): "cooldown-ended"}),
        ):
            queue = remeasurement_queue(self.conn, [v1], matrix, now=now,
                                        cooldowns=cooldowns, unstable=unstable)
            self.assertEqual({scope(item): item["reason"] for item in queue}, expected)
        self.assertTrue(all(profile["pass_rate"] == 1 for profile in build_profiles(self.conn)))

    def test_queue_starts_on_fresh_db_and_ignores_unregistered_hints(self):
        v1 = catalog_entry()
        matrix = {matrix_key(v1): {("ocr", "suite-v1"): True}}
        queue = remeasurement_queue(self.conn, [v1], matrix, now=0, hints={scope(row())})
        self.assertEqual([(scope(item), item["reason"]) for item in queue],
                         [(scope(row(category="ocr")), "unmeasured")])


if __name__ == "__main__":
    unittest.main()
