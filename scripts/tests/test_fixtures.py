import unittest

from scripts.intelligence.fixtures import cases


class FixturesTests(unittest.TestCase):
    def test_seeded_cases_have_unique_ids_categories_and_structural_answers(self):
        generated = cases(seed=1217)
        self.assertEqual(len(generated), 4)
        self.assertEqual(len({case["id"] for case in generated}), 4)
        self.assertEqual({case["category"] for case in generated},
                         {"search", "debugging", "extraction", "tools"})
        for case in generated:
            self.assertEqual(set(case), {"id", "prompt", "expected", "category"})
            self.assertIsInstance(case["prompt"], str)
            self.assertIsInstance(case["expected"], dict)
            self.assertTrue(case["id"] and case["prompt"] and case["expected"])

    def test_same_seed_is_repeatable_and_other_seed_changes_task_order(self):
        first = cases(seed=1217)
        self.assertEqual(first, cases(seed=1217))
        self.assertNotEqual(first, cases(seed=1218))

    def test_expected_values_are_fixed_calculations(self):
        by_category = {case["category"]: case["expected"] for case in cases(seed=1217)}
        self.assertEqual(by_category["search"], {"winner": "cedar", "score": 9})
        self.assertEqual(by_category["debugging"], {"bug": "range-stop-exclusive", "result": 14})
        self.assertEqual(by_category["extraction"], {"rows": 3, "total": 17})
        self.assertEqual(by_category["tools"], {"calls": [
            {"tool": "lookup", "argument": "left"},
            {"tool": "lookup", "argument": "right"},
            {"tool": "sum", "arguments": [8, 9]},
        ], "total": 17})

    def test_each_prompt_states_exact_json_key_and_type_schema(self):
        expected_schemas = {
            "search": '{"winner":"string","score":"integer"}',
            "debugging": '{"bug":"string","result":"integer"}',
            "extraction": '{"rows":"integer","total":"integer"}',
            "tools": '{"calls":"array<object>","total":"integer"}',
        }
        for case in cases(seed=1217):
            with self.subTest(category=case["category"]):
                self.assertIn(expected_schemas[case["category"]], case["prompt"])

    def test_debugging_fixture_shows_buggy_code_and_explicit_repair_goal(self):
        task = next(case for case in cases(seed=1217) if case["category"] == "debugging")
        self.assertIn("range(2, 5)", task["prompt"])
        self.assertIn("must include 2, 3, 4, and 5", task["prompt"])
        self.assertIn("range-stop-exclusive", task["prompt"])


if __name__ == "__main__":
    unittest.main()
