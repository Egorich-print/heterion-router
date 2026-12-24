#!/usr/bin/env python3
"""Снимок-файл: `snapshots/<date>.jsonl`, append-only и детерминированный.

Один файл — один день. Файл пишется через временный сосед + `os.replace`
(атомарно на одной ФС), но только если целевого файла ещё нет. Повторная
запись того же содержимого — no-op, другое содержимое под тем же именем —
ошибка: день снимка не переписывается, новый замер получает новую `as_of`.
"""

from __future__ import annotations

import hashlib
import json
import os
import tempfile
from pathlib import Path

from .records import ModelRecord, RecordError

ROOT = Path(__file__).resolve().parents[2]
INTEL_DIR = ROOT / "docs" / "research" / "intelligence"
SNAPSHOT_DIR = INTEL_DIR / "snapshots"
RAW_DIR = INTEL_DIR / "raw"


class SnapshotError(ValueError):
    pass


def snapshot_path(as_of: str, *, directory: Path | None = None) -> Path:
    return (directory or SNAPSHOT_DIR) / f"{as_of}.jsonl"


def _serialize(records: list[ModelRecord]) -> bytes:
    lines = []
    for rec in records:
        rec.validate()
        verify_raw_evidence(rec)
        lines.append(json.dumps(rec.to_json(), ensure_ascii=False, sort_keys=True))
    return ("\n".join(lines) + ("\n" if lines else "")).encode("utf-8")


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def write_snapshot(
    records: list[ModelRecord],
    *,
    directory: Path | None = None,
    as_of: str | None = None,
) -> tuple[Path, str]:
    """Записать снимок. Возвращает (путь, sha256 содержимого)."""
    if not records:
        raise SnapshotError("refusing to write an empty snapshot")
    dates = {rec.as_of for rec in records}
    if len(dates) != 1:
        raise SnapshotError(f"one snapshot file = one as_of, got {sorted(dates)}")
    date = as_of or next(iter(dates))
    if date not in dates:
        raise SnapshotError(f"as_of {date} does not match records {sorted(dates)}")

    path = snapshot_path(date, directory=directory)
    payload = _serialize(records)
    digest = sha256_bytes(payload)

    if path.exists():
        existing = path.read_bytes()
        if existing == payload:
            return path, digest  # идемпотентный повтор
        raise SnapshotError(
            f"{path} already exists with different content; snapshots are append-only — "
            "use a new as_of instead of rewriting history"
        )

    path.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp = tempfile.mkstemp(dir=path.parent, prefix=".snapshot-", suffix=".tmp")
    try:
        with os.fdopen(fd, "wb") as fh:
            fh.write(payload)
            fh.flush()
            os.fsync(fh.fileno())
        os.replace(tmp, path)
    except BaseException:
        if os.path.exists(tmp):
            os.unlink(tmp)
        raise
    return path, digest


def read_snapshot(path: Path | str) -> list[ModelRecord]:
    path = Path(path)
    records: list[ModelRecord] = []
    with path.open("r", encoding="utf-8") as fh:
        for lineno, line in enumerate(fh, 1):
            line = line.strip()
            if not line:
                continue
            try:
                data = json.loads(line)
            except json.JSONDecodeError as exc:
                raise SnapshotError(f"{path}:{lineno}: invalid JSON: {exc}") from exc
            try:
                records.append(ModelRecord.from_json(data))
            except RecordError as exc:
                raise SnapshotError(f"{path}:{lineno}: {exc}") from exc
    if not records:
        raise SnapshotError(f"{path}: empty snapshot")
    return records


def verify_raw_evidence(
    rec: ModelRecord, *, intelligence_dir: Path | None = None
) -> None:
    """Fail closed unless measured evidence is a local capture with matching SHA-256.

    `raw_ref` is relative to docs/research/intelligence; resolved paths may not
    escape that directory, including through symlinks. Synthetic fixtures do not
    need raw captures.
    """
    if rec.evidence_class != "measured":
        return
    if not rec.raw_ref or not rec.raw_sha256:
        raise SnapshotError("measured evidence requires raw_ref and raw_sha256")

    root = (intelligence_dir or INTEL_DIR).resolve()
    raw_path = (root / rec.raw_ref).resolve()
    try:
        raw_path.relative_to(root)
    except ValueError as exc:
        raise SnapshotError("raw_ref must stay inside docs/research/intelligence") from exc
    if not raw_path.is_file():
        raise SnapshotError(f"raw evidence file not found: {rec.raw_ref}")
    actual = sha256_bytes(raw_path.read_bytes())
    if actual != rec.raw_sha256:
        raise SnapshotError(
            f"raw evidence sha256 mismatch for {rec.raw_ref}: {actual} != {rec.raw_sha256}"
        )
    sidecar = raw_path.with_suffix(raw_path.suffix + ".sha256")
    if not sidecar.is_file() or sidecar.read_text(encoding="utf-8").strip() != actual:
        raise SnapshotError(f"raw evidence sha256 sidecar missing or mismatched: {sidecar}")


def raw_dir_for(as_of: str, source: str) -> Path:
    return RAW_DIR / as_of / source