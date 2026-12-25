import hashlib
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import Mock

from intelligence import grader, runner


class GraderTests(unittest.TestCase):
    def test_strict_json_object(self):
        expected = {"a": [1, {"ok": True}], "b": None}
        self.assertTrue(grader.grade('{"b":null,"a":[1,{"ok":true}]}', expected))
        for actual in ('{}', '[]', 'null', 'not JSON', '{"a":1,"a":2}',
                       '{"a":[true,{"ok":true}],"b":null}',
                       '{"a":[1,{"ok":1}],"b":null}',
                       '{"a":[1,{"ok":true}],"b":null,"extra":0}',
                       '{"a":[1,{"ok":true,"ok":true}],"b":null}',
                       '{"a":[1,{"ok":true}],"b":NaN}'):
            with self.subTest(actual=actual):
                self.assertFalse(grader.grade(actual, expected))
        self.assertFalse(grader.grade('{"x":0.100000000000000001}', {"x": 0.1}))


class RunnerTests(unittest.TestCase):
    def setUp(self):
        root = Path(__file__).resolve().parents[2]
        work = Path(self.enterContext(tempfile.TemporaryDirectory(dir=root)))
        self.manifest = work / "manifest.json"
        self.files = {name: work / name for name in (
            "b0", "b1", "build", "rules", "catalog", "grader", "variants", "split"
        )}
        for name, path in self.files.items():
            path.write_text(f"mock {name}", encoding="utf-8")
        self.files["grader"].write_bytes(Path(grader.__file__).read_bytes())
        self.files["variants"].write_text(json.dumps([
            {"id": "case-1", "prompt": "add 1 and 2", "category": "math",
             "expected": {"total": 3}},
        ]), encoding="utf-8")
        self.versions = {"model": "synthetic-v1"}
        self.generation = {"temperature": 0}
        self.limits = {"max_output_tokens": 32, "external_calls": 0}
        self.seal = self.prepare()

    def prepare(self):
        return runner.prepare_manifest(self.manifest, self.files, versions=self.versions,
                                       generation=self.generation, limits=self.limits)

    def run_mock(self, mock):
        return runner.run(self.manifest, self.seal, self.files, "case-1", "mock/model", mock)

    @staticmethod
    def answer(prompt, attempt_id, variant_id, **changes):
        return {"attempt_id": attempt_id, "variant_id": variant_id, "model": "mock/model",
                "cached": False, "actual": '{"total":3}'} | changes

    def test_manifest_before_two_independent_identical_inputs(self):
        def answer(prompt, attempt_id, variant_id):
            manifest = json.loads(self.manifest.read_bytes())
            self.assertEqual(manifest, {
                "sha256": {name: hashlib.sha256(path.read_bytes()).hexdigest()
                           for name, path in self.files.items()},
                "seed": 1217, "versions": self.versions,
                "generation": self.generation, "limits": self.limits,
            })
            return self.answer(prompt, attempt_id, variant_id)

        mock = Mock(side_effect=answer)
        rows = self.run_mock(mock)
        self.assertEqual(mock.call_count, 2)
        a, b = [call.args for call in mock.call_args_list]
        self.assertEqual((a[0], a[2]), (b[0], b[2]))
        self.assertNotEqual(a[1], b[1])
        self.assertEqual([row["attempt_id"] for row in rows], [a[1], b[1]])
        self.assertEqual([row["outcome"] for row in rows], ["pass", "pass"])
        self.assertNotIn("total", json.dumps(rows))

    def test_modified_grader_rejected_before_mock(self):
        self.files["grader"].write_text("raise AssertionError('must not execute')")
        mock = Mock()
        with self.assertRaisesRegex(ValueError, "grader"):
            self.run_mock(mock)
        mock.assert_not_called()

    def test_rewritten_manifest_rejected_before_mock(self):
        self.manifest.write_bytes(self.manifest.read_bytes() + b" ")
        mock = Mock()
        with self.assertRaisesRegex(ValueError, "manifest"):
            self.run_mock(mock)
        mock.assert_not_called()

    def test_cached_control_with_fresh_id_is_rejected(self):
        mock = Mock(side_effect=lambda *args: self.answer(*args, cached=True))
        self.assertEqual(self.run_mock(mock)[0]["reason"], "cached")

    def test_replayed_response_is_rejected(self):
        first = None

        def replay(*args):
            nonlocal first
            if first is None:
                first = self.answer(*args)
            return first

        mock = Mock(side_effect=replay)
        rows = self.run_mock(mock)
        self.assertEqual(mock.call_count, 2)
        self.assertEqual([row["outcome"] for row in rows], ["pass", "fail"])
        self.assertEqual(rows[1]["reason"], "attempt_id")

    def test_wrong_variant_model_or_answer_fails(self):
        for reason, changes in (("variant_id", {"variant_id": "other"}),
                                ("model", {"model": "mock/other"}),
                                ("answer", {"actual": '{"total":4}'})):
            with self.subTest(reason=reason):
                def wrong(prompt, attempt_id, variant_id):
                    response = self.answer(prompt, attempt_id, variant_id)
                    response.update(changes)
                    return response

                self.assertEqual([(row["outcome"], row["reason"])
                                  for row in self.run_mock(wrong)], [("fail", reason)] * 2)
