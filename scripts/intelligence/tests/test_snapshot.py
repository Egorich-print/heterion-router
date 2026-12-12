import tempfile
import unittest
from pathlib import Path

from intelligence.records import ModelRecord
from intelligence.snapshot import SnapshotError, read_snapshot, sha256_bytes, write_snapshot


def rec(model_id="deepseek-v4.1-flash-free", value=32.0, as_of="2026-12-11"):
    return ModelRecord(
        provider="opencode-free", model_id=model_id, as_of=as_of, source="aa",
        source_url="synthetic:fixture/aa", evidence_class="synthetic",
        confidence="high", general=value,
    )


class SnapshotFileTests(unittest.TestCase):
    def test_append_only_refuses_different_content_same_day(self):
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            path, digest = write_snapshot([rec(value=32.0)], directory=directory)
            self.assertEqual(len(digest), 64)
            # идемпотентный повтор
            path2, digest2 = write_snapshot([rec(value=32.0)], directory=directory)
            self.assertEqual(path, path2)
            self.assertEqual(digest, digest2)
            # другая оценка под той же датой — отказ
            with self.assertRaises(SnapshotError):
                write_snapshot([rec(value=33.0)], directory=directory)

    def test_one_date_per_file(self):
        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaises(SnapshotError):
                write_snapshot(
                    [rec(as_of="2026-12-11"), rec(model_id="x", as_of="2026-12-12")],
                    directory=Path(tmp),
                )

    def test_round_trip(self):
        with tempfile.TemporaryDirectory() as tmp:
            path, _ = write_snapshot([rec()], directory=Path(tmp))
            records = read_snapshot(path)
            self.assertEqual(len(records), 1)
            self.assertEqual(records[0].general, 32.0)
            self.assertEqual(sha256_bytes(path.read_bytes()), sha256_bytes(path.read_bytes()))

    def test_empty_snapshot_rejected(self):
        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaises(SnapshotError):
                write_snapshot([], directory=Path(tmp))


if __name__ == "__main__":
    unittest.main()
