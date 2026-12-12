import sys
import unittest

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

    def test_operator_profile_is_separate_from_intel_profile(self):
        self.assertNotEqual(scrape.INTEL_PROFILE, scrape.OPERATOR_PROFILE)


if __name__ == "__main__":
    unittest.main()
