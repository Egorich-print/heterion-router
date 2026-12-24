"""P0 offline controls; the callback must be a trusted, in-process mock."""

import hashlib
import json
from pathlib import Path
from uuid import uuid4

from . import grader

_ARTIFACTS = {"b0", "b1", "build", "rules", "catalog", "grader", "variants", "split"}


def _sha256(data):
    return hashlib.sha256(data).hexdigest()


_GRADER_SHA256 = _sha256(Path(grader.__file__).read_bytes())


def _artifacts(files, expected=None):
    if files.keys() != _ARTIFACTS:
        raise ValueError("manifest requires exactly: " + ", ".join(sorted(_ARTIFACTS)))
    digests = {}
    for name in sorted(files):
        try:
            data = Path(files[name]).read_bytes()
        except OSError as exc:
            raise ValueError(f"cannot read artifact: {name}") from exc
        digests[name] = _sha256(data)
        if expected is not None and digests[name] != expected[name]:
            raise ValueError(f"artifact changed: {name}")
        if name == "variants":
            variants = data
    if digests["grader"] != _GRADER_SHA256:
        raise ValueError("grader does not match the loaded checker")
    return digests, variants


def prepare_manifest(path, files, *, versions, generation, limits):
    """Write manifest.json before any mock call; return its SHA-256 separately."""
    digests, _ = _artifacts(files)
    data = json.dumps({"seed": 1217, "sha256": digests, "versions": versions,
                       "generation": generation, "limits": limits},
                      allow_nan=False, sort_keys=True, indent=2).encode() + b"\n"
    with Path(path).open("xb") as output:
        output.write(data)
    return _sha256(data)


def _verify(path, seal, files):
    try:
        data = Path(path).read_bytes()
    except OSError as exc:
        raise ValueError("cannot read manifest") from exc
    if _sha256(data) != seal:
        raise ValueError("manifest changed")
    return _artifacts(files, json.loads(data)["sha256"])[1]


def _reason(response, attempt_id, variant_id, model, expected):
    if type(response) is not dict:
        return "response"
    if response.get("cached") is not False:
        return "cached"
    for key, value in (("attempt_id", attempt_id), ("variant_id", variant_id), ("model", model)):
        if response.get(key) != value:
            return key
    return None if grader.grade(response.get("actual"), expected) else "answer"


def run(path, seal, files, variant_id, model, mock):
    """Run one bound variant twice; return metadata only, including failed attempts."""
    cases = grader.decode(_verify(path, seal, files))
    if type(cases) is not list or any(type(case) is not dict for case in cases):
        raise ValueError("invalid variants")
    matches = [case for case in cases if case.get("id") == variant_id]
    if (not isinstance(variant_id, str) or not variant_id or len(matches) != 1
            or type(matches[0].get("prompt")) is not str
            or type(matches[0].get("expected")) is not dict):
        raise ValueError("invalid variant")
    if not isinstance(model, str) or not model:
        raise ValueError("invalid model")
    case = matches[0]
    rows = []
    for _ in range(2):
        attempt_id = uuid4().hex
        response = mock(case["prompt"], attempt_id, variant_id)
        _verify(path, seal, files)
        reason = _reason(response, attempt_id, variant_id, model, case["expected"])
        rows.append({"attempt_id": attempt_id, "variant_id": variant_id, "model": model,
                     "outcome": "fail" if reason else "pass", "reason": reason})
    return rows
