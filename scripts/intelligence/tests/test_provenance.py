import hashlib
import tempfile
import unittest
from pathlib import Path

from intelligence import schema
from intelligence.importer import ImportError_, import_records
from intelligence.records import ModelRecord
from intelligence.snapshot import SnapshotError, verify_raw_evidence


def measured(raw_ref=None, raw_sha256=None):
    return ModelRecord(
        provider="provider", model_id="model", as_of="2026-12-11",
        source="aa", source_url="https://artificialanalysis.ai/models/model",
        evidence_class="measured", confidence="medium", general=32,
        raw_ref=raw_ref, raw_sha256=raw_sha256,
    )


class ProvenanceTests(unittest.TestCase):
    def test_measured_evidence_requires_local_raw_and_matching_hash(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "intelligence"
            raw = root / "raw/2026-12-11/aa/model.txt"
            raw.parent.mkdir(parents=True)
            raw.write_text("captured page", encoding="utf-8")
            digest = hashlib.sha256(raw.read_bytes()).hexdigest()
            raw.with_suffix(raw.suffix + ".sha256").write_text(digest + "\n", encoding="utf-8")
            rec = measured("raw/2026-12-11/aa/model.txt", digest)
            verify_raw_evidence(rec, intelligence_dir=root)
            with self.assertRaises(SnapshotError):
                verify_raw_evidence(measured(), intelligence_dir=root)
            with self.assertRaises(SnapshotError):
                verify_raw_evidence(
                    measured("raw/2026-12-11/aa/model.txt", "0" * 64),
                    intelligence_dir=root,
                )

    def test_measured_source_url_requires_http_host(self):
        from intelligence.records import RecordError
        from dataclasses import replace
        record = measured()
        for url in ("https://", "http:///model", "synthetic:fixture"):
            with self.subTest(url=url), self.assertRaises(RecordError):
                replace(record, source_url=url).validate()

    def test_measured_snapshot_write_checks_local_provenance(self):
        from intelligence.snapshot import write_snapshot
        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaises(SnapshotError):
                write_snapshot([measured()], directory=Path(tmp))

    def test_raw_reference_cannot_escape_intelligence_directory(self):
        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaises(SnapshotError):
                verify_raw_evidence(
                    measured("../../outside.txt", "0" * 64),
                    intelligence_dir=Path(tmp),
                )

    def test_import_refuses_measured_without_raw_evidence(self):
        conn = __import__("sqlite3").connect(":memory:")
        try:
            schema.init_schema(conn)
            with self.assertRaises(ImportError_):
                import_records(conn, [measured()], apply=False)
            self.assertEqual(
                conn.execute("SELECT COUNT(*) FROM model_intelligence").fetchone()[0], 0
            )
        finally:
            conn.close()


if __name__ == "__main__":
    unittest.main()
