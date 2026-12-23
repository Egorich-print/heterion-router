import importlib.util
import json
import math
import os
import stat
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[1] / "apply_agent_roster.py"
spec = importlib.util.spec_from_file_location("apply_agent_roster", SCRIPT)
roster_tool = importlib.util.module_from_spec(spec)
spec.loader.exec_module(roster_tool)

MODEL = "custom_provider:heterion/provider/model-a"


class ApplyAgentRosterTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        self.registry = self.root / "registry.json"
        self.registry.write_text(json.dumps([{"id": "provider", "models": [{"id": "model-a"}]}]))
        self.roster = self.root / "roster.json"
        self.agents = self.root / "agents"
        self.agent = self.agents / "test-agent" / "agent.md"
        self.agent.parent.mkdir(parents=True)
        self.original = "---\nname: test-agent\nmodel: old\neffort: low\n---\nbody verbatim\n"
        self.agent.write_text(self.original)
        self.entry = {
            "agent": "test-agent", "role": "test", "task_class": "edit",
            "primary": MODEL, "fallback": None, "effort": "high",
            "paid": False, "rationale": "fixture",
        }
        self.roster.write_text(json.dumps([self.entry]))
        self.tasks = self.root / "tasks.json"
        self.tasks.write_text(json.dumps({"version": 1, "tasks": {"edit": {}, "test": {}}}))
        self.evidence = self.root / "evidence.json"
        evidence = {"format": 1, "routes": {MODEL: {
            "cost_class": "free", "efforts": ["high"],
            "source": "fixture", "source_url": "https://example.invalid/evidence",
            "as_of": "2026-12-11"}}}
        self.evidence.write_text(json.dumps(evidence))

    def tearDown(self):
        self.tmp.cleanup()

    def test_dry_run_is_default_and_does_not_write(self):
        result = roster_tool.run(self.roster, self.registry, self.agents, False, 0, set(), self.evidence, self.tasks)
        self.assertIn("WOULD UPDATE", result[0])
        self.assertEqual(self.agent.read_text(), self.original)

    def test_apply_updates_only_frontmatter_and_backup_then_is_idempotent(self):
        result = roster_tool.run(self.roster, self.registry, self.agents, True, 0, set(), self.evidence, self.tasks)
        self.assertIn("UPDATED", result[0])
        updated = self.agent.read_text()
        self.assertIn(f"model: {json.dumps(MODEL)}\n", updated)
        self.assertIn("body verbatim\n", updated)
        backups = list(self.agent.parent.glob("agent.md.*.bak"))
        self.assertEqual(len(backups), 1)
        self.assertEqual(backups[0].read_text(), self.original)
        result = roster_tool.run(self.roster, self.registry, self.agents, True, 0, set(), self.evidence, self.tasks)
        self.assertIn("UNCHANGED", result[0])
        self.assertEqual(len(list(self.agent.parent.glob("agent.md.*.bak"))), 1)

    def test_unknown_model_unknown_fields_and_effort_are_rejected(self):
        for field, value in (("primary", "custom_provider:heterion/provider/absent"),
                             ("effort", "extreme")):
            row = dict(self.entry, **{field: value})
            self.roster.write_text(json.dumps([row]))
            with self.assertRaises(roster_tool.RosterError):
                roster_tool.load_roster(self.roster, roster_tool.load_registry(self.registry), 0, set(), self.evidence, self.tasks)
        row = dict(self.entry, unexpected=True)
        self.roster.write_text(json.dumps([row]))
        with self.assertRaises(roster_tool.RosterError):
            roster_tool.load_roster(self.roster, roster_tool.load_registry(self.registry), 0, set(), self.evidence, self.tasks)

    def test_paid_requires_budget_and_allowlist(self):
        self.entry["paid"] = True
        self.roster.write_text(json.dumps([self.entry]))
        evidence = json.loads(self.evidence.read_text())
        evidence["routes"][MODEL]["cost_class"] = "paid"
        self.evidence.write_text(json.dumps(evidence))
        keys = roster_tool.load_registry(self.registry)
        with self.assertRaises(roster_tool.RosterError):
            roster_tool.load_roster(self.roster, keys, 0, {MODEL}, self.evidence, self.tasks)
        with self.assertRaises(roster_tool.RosterError):
            roster_tool.load_roster(self.roster, keys, 1, set(), self.evidence, self.tasks)
        roster_tool.load_roster(self.roster, keys, 1, {MODEL}, self.evidence, self.tasks)

    def test_paid_false_is_not_free_evidence_and_routes_require_exact_provenance(self):
        keys = roster_tool.load_registry(self.registry)
        self.evidence.write_text(json.dumps({"format": 1, "routes": {}}))
        with self.assertRaises(roster_tool.RosterError):
            roster_tool.load_roster(self.roster, keys, 0, set(), self.evidence, self.tasks)
        evidence = {"format": 1, "routes": {MODEL: {
            "cost_class": "paid", "efforts": ["high"], "source": "fixture",
            "source_url": "https://example.invalid/evidence", "as_of": "2026-12-11"}}}
        self.evidence.write_text(json.dumps(evidence))
        with self.assertRaises(roster_tool.RosterError):
            roster_tool.load_roster(self.roster, keys, 1, {MODEL}, self.evidence, self.tasks)
        self.entry["paid"] = True
        self.roster.write_text(json.dumps([self.entry]))
        with self.assertRaises(roster_tool.RosterError):
            roster_tool.load_roster(self.roster, keys, 0, {MODEL}, self.evidence, self.tasks)

    def test_fallback_needs_its_own_noncontradictory_evidence(self):
        self.entry["fallback"] = MODEL
        self.entry["paid"] = True
        self.roster.write_text(json.dumps([self.entry]))
        with self.assertRaises(roster_tool.RosterError):
            roster_tool.load_roster(self.roster, roster_tool.load_registry(self.registry), 5, {MODEL}, self.evidence, self.tasks)

    def test_budget_must_be_finite_positive_when_paid(self):
        self.entry["paid"] = True
        self.roster.write_text(json.dumps([self.entry]))
        for budget in (0, -1, math.nan, math.inf, -math.inf):
            with self.assertRaises(roster_tool.RosterError):
                roster_tool.load_roster(self.roster, roster_tool.load_registry(self.registry), budget, {MODEL}, self.evidence, self.tasks)

    def test_task_class_must_be_in_tasks_json(self):
        self.entry["task_class"] = "imaginary"
        self.roster.write_text(json.dumps([self.entry]))
        with self.assertRaises(roster_tool.RosterError):
            roster_tool.load_roster(self.roster, roster_tool.load_registry(self.registry), 0, set(), self.evidence, self.tasks)

    def test_agent_path_components_and_symlinks_are_rejected(self):
        for name in (".", ".."):
            with self.assertRaises(roster_tool.RosterError):
                roster_tool.validate_agent_name(name)
        outside = self.root / "outside"
        outside.mkdir()
        (self.agents / "test-agent").rename(self.agents / "real-agent")
        (self.agents / "test-agent").symlink_to(outside, target_is_directory=True)
        with self.assertRaises(roster_tool.RosterError):
            roster_tool.run(self.roster, self.registry, self.agents, True, 0, set(), self.evidence, self.tasks)

    def test_preflight_validates_all_before_any_write_and_preserves_mode(self):
        second = dict(self.entry, agent="second")
        (self.agents / "second").mkdir()
        second_file = self.agents / "second" / "agent.md"
        second_file.write_text("invalid\n")
        self.roster.write_text(json.dumps([self.entry, second]))
        with self.assertRaises(roster_tool.RosterError):
            roster_tool.run(self.roster, self.registry, self.agents, True, 0, set(), self.evidence, self.tasks)
        self.assertEqual(self.agent.read_text(), self.original)
        self.assertEqual(list(self.agent.parent.glob("*.bak")), [])

    def test_frontmatter_rejects_multiline_model_value_and_backup_preserves_mode(self):
        row = dict(self.entry, primary="line1\nline2")
        with self.assertRaises(roster_tool.RosterError):
            roster_tool.edit_frontmatter(self.agent, row)
        self.agent.write_text("---\nname: test-agent\nmodel: |\n  old multiline\neffort: low\n---\nbody\n")
        with self.assertRaises(roster_tool.RosterError):
            roster_tool.edit_frontmatter(self.agent, self.entry)
        self.agent.write_text(self.original)
        self.agent.chmod(0o640)
        roster_tool.run(self.roster, self.registry, self.agents, True, 0, set(), self.evidence, self.tasks)
        backup = next(self.agent.parent.glob("agent.md.*.bak"))
        self.assertEqual(stat.S_IMODE(backup.stat().st_mode), 0o640)

    def test_invalid_frontmatter_refuses_without_changes(self):
        self.agent.write_text("no frontmatter\n")
        with self.assertRaises(roster_tool.RosterError):
            roster_tool.edit_frontmatter(self.agent, self.entry)
        self.assertEqual(self.agent.read_text(), "no frontmatter\n")


if __name__ == "__main__":
    unittest.main()
