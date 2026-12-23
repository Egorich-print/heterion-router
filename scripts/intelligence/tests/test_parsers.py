import unittest
from pathlib import Path

from intelligence.parsers import parse_aa_model_page

# scripts/intelligence/tests -> repo root = parents[3]
FIXTURES = Path(__file__).resolve().parents[3] / "docs" / "research" / "intelligence" / "fixtures" / "aa"


class AAParserTests(unittest.TestCase):
    def setUp(self):
        self.deepseek = (FIXTURES / "deepseek-v4.1-flash.synthetic.txt").read_text(encoding="utf-8")
        self.qwen4b = (FIXTURES / "qwen3.5-4b-no-score.synthetic.txt").read_text(encoding="utf-8")
        self.layout = (FIXTURES / "layout-changed.synthetic.txt").read_text(encoding="utf-8")

    def test_aa_model_page_parses_deepseek_score(self):
        result = parse_aa_model_page(self.deepseek)
        self.assertTrue(result.ok())
        self.assertEqual(result.fields["general"], 32.0)
        self.assertEqual(result.fields["coding"], 28.0)
        self.assertEqual(result.fields["agentic"], 21.0)
        self.assertAlmostEqual(result.fields["time_per_task_min"], 11.1)
        self.assertAlmostEqual(result.fields["cost_per_task_usd"], 0.60)
        self.assertAlmostEqual(result.fields["price_in"], 0.30)
        self.assertAlmostEqual(result.fields["price_out"], 1.20)
        self.assertEqual(result.fields["context"], 128000)
        self.assertIs(result.fields["tools"], True)
        self.assertIs(result.fields["reasoning"], False)
        self.assertIs(result.fields["vision"], True)

    def test_qwen4b_unknown_stays_null(self):
        result = parse_aa_model_page(self.qwen4b)
        self.assertTrue(result.ok())
        for dim in ("general", "coding", "agentic"):
            self.assertIsNone(result.fields[dim], f"{dim} must stay null, not 0")
        self.assertEqual(result.fields["context"], 32000)
        self.assertTrue(any("unknown" in note for note in result.notes))

    def test_layout_change_is_source_failed_not_guessed(self):
        result = parse_aa_model_page(self.layout)
        self.assertEqual(result.status, "source_failed")
        self.assertEqual(result.fields, {})

    def test_missing_vision_line_is_null_not_false(self):
        result = parse_aa_model_page(self.qwen4b)
        self.assertIsNone(result.fields["vision"])

    def test_empty_page_is_source_failed(self):
        self.assertEqual(parse_aa_model_page("").status, "source_failed")


if __name__ == "__main__":
    unittest.main()
