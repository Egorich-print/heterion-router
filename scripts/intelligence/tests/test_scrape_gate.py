import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

from intelligence import scrape


class ScrapeGateTests(unittest.TestCase):
    def test_live_run_requires_confirm(self):
        code = scrape.main([])
        self.assertEqual(code, 2)
        self.assertNotIn("camoufox", sys.modules, "no CamouFox import before --confirm")

    def test_plan_creates_one_job_per_aa_slug(self):
        sources = scrape.load_sources()
        jobs = scrape.plan_fetches(sources, only=["aa-model"])
        self.assertEqual(len(jobs), len(sources["aa_slugs"]))
        for job in jobs:
            self.assertTrue(job.url.startswith("https://artificialanalysis.ai/models/"))
            self.assertNotIn("{slug}", job.url)

    def test_plan_skips_disabled_sources(self):
        sources = scrape.load_sources()
        sources["sources"][0]["enabled"] = False
        jobs = scrape.plan_fetches(sources, only=["aa-model"])
        self.assertEqual(jobs, [])

    def test_challenge_markers_detected(self):
        self.assertTrue(scrape.looks_like_challenge("Just a moment..."))
        self.assertFalse(scrape.looks_like_challenge("DeepSeek scores 32"))

    def test_only_success_http_responses_can_become_evidence(self):
        self.assertTrue(scrape.is_success_status(200))
        self.assertTrue(scrape.is_success_status(299))
        for status in (None, 0, 199, 300, 404, 500):
            self.assertFalse(scrape.is_success_status(status))

    def test_failed_response_stops_before_body_and_reports_failure(self):
        for status in (401, 403, 429, 404, None):
            with self.subTest(status=status), tempfile.TemporaryDirectory() as temp, \
                 patch.object(scrape, "_open_browser") as browser, \
                 patch.object(scrape, "INTEL_DIR", Path(temp)), \
                 patch.object(scrape, "load_sources", return_value={"sources": [
                     {"id": name, "kind": "page", "url_template": "https://example.invalid/" + name}
                     for name in ("x", "y")
                 ]}):
                page = browser.return_value.__enter__.return_value.new_page.return_value
                page.goto.return_value = SimpleNamespace(status=status) if status else None
                self.assertEqual(scrape.main(["--confirm", "--date", "2026-12-12"]), 1)
                page.goto.assert_called_once()
                page.inner_text.assert_not_called()
                report = Path(temp, "raw/2026-12-12/scrape-run.json").read_text()
                self.assertIn("https://example.invalid/x", report)

    def test_scraper_uses_dedicated_profile(self):
        self.assertEqual(scrape.INTEL_PROFILE.name, "profile")
        self.assertIn("camoufox-intelligence", str(scrape.INTEL_PROFILE))


if __name__ == "__main__":
    unittest.main()
