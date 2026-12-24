#!/usr/bin/env python3
"""CamouFox-скрапер публичных страниц (W1/M1, §7 плана).

Живой прогон — только явной ops-командой `--confirm`. Без него скрипт печатает
инструкцию и выходит с кодом 2, **не трогая сеть и не импортируя CamouFox**:
CI гоняет только фикстуры.

Ограничения, которые нельзя ослабить молча:

* отдельный чистый профиль `~/.local/share/camoufox-intelligence/profile`;
* локальный бинарник Camoufox, без скачивания; geoip и humanize выключены;
* 401 / 403 / 429 / Cloudflare challenge — остановка всего прогона без обхода;
* страницу невозможно проверить — остановка всего прогона, запись не создаётся.

Замечание о честности: конкретный вызов CamouFox ниже собран по §7 плана и
документации `cf.py`, но **живым прогоном не проверялся**. Первый
`--confirm`-запуск обязан подтвердить API — это записано как блокер в отчёте.
"""

from __future__ import annotations

import argparse
import datetime as _dt
import hashlib
import json
import random
import sys
import time
from dataclasses import dataclass
from pathlib import Path

if __package__ in (None, ""):
    sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
    from intelligence import snapshot  # type: ignore
    from intelligence.parsers import parse_aa_model_page  # type: ignore
else:
    from . import snapshot
    from .parsers import parse_aa_model_page

ROOT = Path(__file__).resolve().parents[2]
INTEL_DIR = ROOT / "docs" / "research" / "intelligence"
SOURCES_PATH = INTEL_DIR / "sources.json"
ALIASES_PATH = INTEL_DIR / "aliases.json"

INTEL_PROFILE = Path.home() / ".local" / "share" / "camoufox-intelligence" / "profile"

CHALLENGE_MARKERS = (
    "just a moment",
    "attention required",
    "cf-chl",
    "captcha",
    "checking your browser",
)

MIN_DELAY_S = 3.0
MAX_DELAY_S = 5.0


@dataclass(frozen=True)
class FetchJob:
    source_id: str
    kind: str
    url: str
    slug: str | None


def load_sources(path: Path | None = None) -> dict:
    return json.loads((path or SOURCES_PATH).read_text(encoding="utf-8"))


def plan_fetches(sources: dict, *, only: list[str] | None = None) -> list[FetchJob]:
    """Чистая функция: список страниц к снятию. Никакой сети — её тестируем."""
    slugs = list((sources.get("aa_slugs") or {}))
    jobs: list[FetchJob] = []
    for source in sources.get("sources", []):
        if not source.get("enabled", True):
            continue
        if only and source["id"] not in only:
            continue
        kind = source["kind"]
        template = source.get("url_template")
        if not template:
            continue
        if kind == "aa-model":
            for slug in slugs:
                jobs.append(FetchJob(source["id"], kind, template.format(slug=slug), slug))
        else:
            jobs.append(FetchJob(source["id"], kind, template, None))
    return jobs


def looks_like_challenge(text: str) -> bool:
    lowered = (text or "").lower()
    return any(marker in lowered for marker in CHALLENGE_MARKERS)


def is_success_status(status: int | None) -> bool:
    """Only successful HTTP responses can become captured evidence."""
    return status is not None and 200 <= status < 300


def _driver_running() -> bool:
    import urllib.error
    import urllib.request

    try:
        with urllib.request.urlopen(DRIVER_HEALTH, timeout=2) as resp:  # noqa: S310 - localhost
            return resp.status == 200
    except (urllib.error.URLError, OSError):
        return False


def _open_browser(profile: Path):
    """Open Camoufox with the locally installed binary and a clean profile."""
    try:
        from camoufox.pkgman import camoufox_path, launch_path
        from camoufox.sync_api import Camoufox  # type: ignore
    except ImportError as exc:  # pragma: no cover - live path only
        raise SystemExit("Camoufox is not installed in this Python environment: " + str(exc))
    binary = launch_path(camoufox_path(download_if_missing=False))
    profile.mkdir(parents=True, exist_ok=True)
    return Camoufox(
        headless=True,
        executable_path=str(binary),
        os="macos",
        locale="de-DE",
        block_webrtc=True,
        persistent_context=True,
        user_data_dir=str(profile),
    )


def _write_raw(as_of: str, source_id: str, slug: str, text: str) -> tuple[str, str]:
    directory = snapshot.raw_dir_for(as_of, source_id)
    directory.mkdir(parents=True, exist_ok=True)
    name = f"{slug}.txt" if slug else "page.txt"
    path = directory / name
    data = text.encode("utf-8")
    digest = hashlib.sha256(data).hexdigest()
    path.write_bytes(data)
    path.with_suffix(path.suffix + ".sha256").write_text(digest + "\n", encoding="utf-8")
    return str(path.relative_to(INTEL_DIR)), digest


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description="CamouFox scraper for public model-intelligence pages.")
    parser.add_argument("--confirm", action="store_true",
                        help="required for a live run; without it nothing touches the network")
    parser.add_argument("--list", action="store_true",
                        help="print the fetch plan and exit (no network, no CamouFox import)")
    parser.add_argument("--date", default=_dt.date.today().isoformat())
    parser.add_argument("--only", nargs="*", default=None, help="source ids")
    parser.add_argument("--limit", type=int, default=0)
    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)

    if args.list:
        jobs = plan_fetches(load_sources(), only=args.only)
        for job in jobs:
            print(f"{job.source_id}\t{job.url}")
        print(f"-- {len(jobs)} job(s); live run needs --confirm", file=sys.stderr)
        return 0

    # Гейт стоит первым: без --confirm не импортируем CamouFox и не ходим в сеть.
    if not args.confirm:
        print(
            "refusing to run: live scraping is an explicit ops command.\n"
            "  dry inventory:  scripts/intelligence/scrape.py --list\n"
            "  live run:       scripts/intelligence/scrape.py --confirm [--only aa-model]",
            file=sys.stderr,
        )
        return 2

    profile = INTEL_PROFILE

    sources = load_sources()
    jobs = plan_fetches(sources, only=args.only)
    if args.limit:
        jobs = jobs[: args.limit]

    results = {"as_of": args.date, "jobs": 0, "ok": 0, "source_failed": 0,
               "needs_operator": 0, "records": 0, "errors": []}
    records = []

    with _open_browser(profile) as browser:  # pragma: no cover - live path
        page = browser.new_page()
        for index, job in enumerate(jobs):
            if index:
                time.sleep(random.uniform(MIN_DELAY_S, MAX_DELAY_S))
            results["jobs"] += 1
            results["last_url"] = job.url
            try:
                resp = page.goto(job.url, wait_until="domcontentloaded", timeout=45000)
                status = getattr(resp, "status", None)
                if status in (401, 403, 429):
                    results["needs_operator"] += 1
                    results["errors"].append(f"{job.source_id}: needs_operator (status={status})")
                    break
                if not is_success_status(status):
                    results["source_failed"] += 1
                    results["errors"].append(f"{job.source_id}: unverifiable HTTP status {status}; stopping run")
                    break
                text = page.inner_text("body")
            except Exception as exc:  # noqa: BLE001 - ops path
                results["source_failed"] += 1
                results["errors"].append(f"{job.source_id}: page unverifiable ({exc}); stopping run")
                break

            if looks_like_challenge(text):
                results["needs_operator"] += 1
                results["errors"].append(f"{job.source_id}: needs_operator (challenge detected)")
                break  # stop on protection; never try to get around it

            raw_ref, digest = _write_raw(args.date, job.source_id, job.slug or "page", text)
            if job.kind != "aa-model":
                continue  # leaderboard/provider pages are raw evidence for now

            parsed = parse_aa_model_page(text)
            if not parsed.ok():
                results["source_failed"] += 1
                results["errors"].append(f"{job.source_id}/{job.slug}: {parsed.notes}")
                continue
            record = {
                "provider": None, "model_id": None,  # проставляет оператор по aliases
                "as_of": args.date, "source": "aa",
                "source_url": job.url, "evidence_class": "measured",
                "confidence": "medium", "aa_slug": job.slug,
                "raw_ref": raw_ref, "raw_sha256": digest,
                **parsed.fields,
            }
            records.append(record)
            results["ok"] += 1

    results["records"] = len(records)
    out = INTEL_DIR / "raw" / args.date / "scrape-run.json"
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(json.dumps({"results": results, "records": records}, ensure_ascii=False, indent=2),
                   encoding="utf-8")
    print(json.dumps(results, ensure_ascii=False, sort_keys=True))
    return int(bool(results["source_failed"] or results["needs_operator"]))


if __name__ == "__main__":
    raise SystemExit(main())
