#!/usr/bin/env python3
"""Codex quota tracker.

Reads the router database, asks chatgpt.com for the usage of every active
Codex OAuth account and renders a self-contained HTML snapshot.

Secrets never leave the process: the access token is decrypted in memory with
the router's own scheme (scrypt + AES-256-GCM, "enc:v1:" format) and only
percentages reach the page.

    python3 scripts/ops/codex_quota.py                 # one snapshot
    python3 scripts/ops/codex_quota.py --watch 300     # refresh every 5 min

Accounts pinned to a proxy are reported as unmeasured: the router fails closed
on egress, so a direct probe would be a lie.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import sqlite3
import sys
import time
import urllib.error
import urllib.request
from datetime import datetime, timedelta, timezone

USAGE_URL = "https://chatgpt.com/backend-api/wham/usage"
SALT = b"omniroute-field-encryption-v1"
PREFIX = "enc:v1:"
MSK = timezone(timedelta(hours=3))


def data_dir_from(default):
    if default:
        return os.path.expanduser(default)
    env = os.environ.get("HETERION_ROUTER_DATA_DIR") or os.environ.get("OMNIROUTE_DATA_DIR")
    if env:
        return os.path.expanduser(env)
    primary = os.path.expanduser("~/.heterion-router")
    if os.path.isdir(primary):
        return primary
    return os.path.expanduser("~/.omniroute")


def load_secret(data_dir):
    path = os.path.join(data_dir, ".env")
    try:
        with open(path, encoding="utf-8") as handle:
            for line in handle:
                line = line.strip()
                if line.startswith("STORAGE_ENCRYPTION_KEY="):
                    return line.split("=", 1)[1].strip().strip('"').strip("'")
    except OSError:
        pass
    raise SystemExit("STORAGE_ENCRYPTION_KEY not found in " + path)


def derive_key(secret):
    return hashlib.scrypt(secret.encode(), salt=SALT, n=16384, r=8, p=1, dklen=32)


def decrypt(key, value):
    if not value:
        return None
    if not value.startswith(PREFIX):
        return value
    from cryptography.hazmat.primitives.ciphers.aead import AESGCM

    _, _, iv, ciphertext, tag = value.split(":", 4)
    plain = AESGCM(key).decrypt(
        bytes.fromhex(iv), bytes.fromhex(ciphertext) + bytes.fromhex(tag), None
    )
    return plain.decode()


def fetch_usage(token, account_id):
    request = urllib.request.Request(USAGE_URL)
    request.add_header("Authorization", "Bearer " + token)
    request.add_header("ChatGPT-Account-Id", account_id)
    request.add_header("originator", "codex_cli_rs")
    request.add_header("User-Agent", "codex_cli_rs/0.1")
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    with opener.open(request, timeout=25) as response:
        return json.loads(response.read().decode())


def collect(data_dir):
    secret = load_secret(data_dir)
    key = derive_key(secret)
    connection = sqlite3.connect(os.path.join(data_dir, "storage.sqlite"))
    try:
        rows = connection.execute(
            "SELECT id, name, access_token, provider_specific_data, proxy_url "
            "FROM provider_connections "
            "WHERE provider = 'codex' AND is_active = 1 ORDER BY name"
        ).fetchall()
    finally:
        connection.close()

    accounts = []
    for connection_id, name, token, specific, proxy_url in rows:
        entry = {"id": connection_id, "name": name or connection_id, "state": "ok"}
        if proxy_url:
            entry["state"] = "proxied"
            accounts.append(entry)
            continue
        account_id = None
        try:
            account_id = json.loads(specific or "{}").get("account_id")
        except ValueError:
            pass
        if not account_id:
            entry["state"] = "no_account_id"
            accounts.append(entry)
            continue
        try:
            payload = fetch_usage(decrypt(key, token) or "", account_id)
        except urllib.error.HTTPError as error:
            entry["state"] = "http_%d" % error.code
            accounts.append(entry)
            continue
        except Exception as error:  # noqa: BLE001 - the page must survive one account
            entry["state"] = "error: " + type(error).__name__
            accounts.append(entry)
            continue
        limits = payload.get("rate_limit") or {}
        primary = limits.get("primary_window") or {}
        secondary = limits.get("secondary_window") or {}
        entry.update(
            {
                "plan": payload.get("plan_type"),
                "allowed": bool(limits.get("allowed")),
                "limit_reached": bool(limits.get("limit_reached")),
                "primary_used": primary.get("used_percent"),
                "primary_reset": primary.get("reset_at"),
                "secondary_used": secondary.get("used_percent"),
                "secondary_reset": secondary.get("reset_at"),
                "credits": (payload.get("credits") or {}).get("balance"),
            }
        )
        accounts.append(entry)
    return accounts


def remaining(used):
    if used is None:
        return None
    return max(0, min(100, 100 - int(round(used))))


def tone(rest):
    if rest is None:
        return "muted"
    if rest <= 3:
        return "bad"
    if rest <= 20:
        return "warn"
    return "ok"


def human_delta(seconds):
    seconds = max(0, int(seconds))
    if seconds < 3600:
        return "%d мин" % max(1, seconds // 60)
    if seconds < 86400:
        return "%d ч %02d мин" % (seconds // 3600, (seconds % 3600) // 60)
    return "%d д %d ч" % (seconds // 86400, (seconds % 86400) // 3600)


def stamp(epoch, now):
    if not epoch:
        return "—"
    moment = datetime.fromtimestamp(epoch, MSK)
    return "%s (через %s)" % (moment.strftime("%d.%m %H:%M"), human_delta(epoch - now))


def render(accounts, generated, refresh):
    known = [a for a in accounts if a.get("primary_used") is not None]
    available = [
        a
        for a in known
        if a.get("allowed")
        and not a.get("limit_reached")
        and (remaining(a.get("primary_used")) or 0) > 3
    ]
    primary_left = sum(remaining(a.get("primary_used")) or 0 for a in known)
    secondary_left = sum(remaining(a.get("secondary_used")) or 0 for a in known)
    soonest = min(
        (
            a["primary_reset"]
            for a in known
            if a.get("primary_reset") and (remaining(a.get("primary_used")) or 0) <= 3
        ),
        default=None,
    )

    cards = []
    for account in accounts:
        name = account["name"]
        plan = (account.get("plan") or "?").upper()
        if account["state"] != "ok":
            cards.append(
                '<article class="card"><header><h2>%s</h2><span class="badge muted">%s</span></header>'
                '<p class="note">Не измерено: %s</p></article>'
                % (name, plan, account["state"])
            )
            continue
        p_rest = remaining(account.get("primary_used"))
        s_rest = remaining(account.get("secondary_used"))
        soft = (account.get("primary_used") or 0) >= 95
        flags = []
        if account.get("limit_reached"):
            flags.append('<span class="badge bad">лимит</span>')
        if soft and not account.get("limit_reached"):
            flags.append('<span class="badge warn">soft-stop</span>')
        if not account.get("allowed") and not flags:
            flags.append('<span class="badge warn">not allowed</span>')
        cards.append(
            '<article class="card">'
            '<header><h2>{name}</h2><span class="badge {ptone}">{plan}</span>{flags}</header>'
            '<div class="row"><span class="label">5 ч</span>'
            '<div class="bar"><i class="{ptone}" style="width:{pwidth}%"></i></div>'
            '<span class="value {ptone}">{prest}%</span></div>'
            '<p class="note">сброс {preset}</p>'
            '<div class="row"><span class="label">неделя</span>'
            '<div class="bar"><i class="{stone}" style="width:{swidth}%"></i></div>'
            '<span class="value {stone}">{srest}%</span></div>'
            '<p class="note">сброс {sreset}</p>'
            '</article>'.format(
                name=name,
                plan=plan,
                ptone=tone(p_rest),
                stone=tone(s_rest),
                pwidth=0 if p_rest is None else p_rest,
                swidth=0 if s_rest is None else s_rest,
                prest="—" if p_rest is None else p_rest,
                srest="—" if s_rest is None else s_rest,
                preset=stamp(account.get("primary_reset"), generated),
                sreset=stamp(account.get("secondary_reset"), generated),
                flags="".join(flags),
            )
        )

    meta_refresh = '<meta http-equiv="refresh" content="%d">' % refresh if refresh else ""
    generated_text = datetime.fromtimestamp(generated, MSK).strftime("%d.%m.%Y %H:%M:%S")
    reset_text = stamp(soonest, generated) if soonest else "—"
    summary = (
        '<div class="stat"><span>%d</span><small>аккаунтов</small></div>'
        '<div class="stat"><span>%d</span><small>доступны сейчас</small></div>'
        '<div class="stat"><span>%d%%</span><small>остаток 5-часовых окон</small></div>'
        '<div class="stat"><span>%d%%</span><small>остаток недельных окон</small></div>'
        '<div class="stat"><span>%s</span><small>ближайший сброс 5 ч</small></div>'
    ) % (len(known), len(available), primary_left, secondary_left, reset_text)

    return (
        TEMPLATE.replace("__META_REFRESH__", meta_refresh)
        .replace("__GENERATED__", generated_text)
        .replace("__SUMMARY__", summary)
        .replace("__CARDS__", chr(10).join(cards))
    )


TEMPLATE = """<!doctype html>
<html lang="ru">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
__META_REFRESH__
<title>Codex quota — Heterion Router</title>
<style>
  :root {
    --bg: #0d1117; --card: #161b22; --border: #1c2430; --line: #2a3341;
    --text: #e6edf3; --muted: #8b98a9; --accent: #4f8cff;
    --ok: #3fb950; --warn: #d29922; --bad: #f85149;
  }
  * { box-sizing: border-box; }
  body { margin: 0; padding: 32px clamp(16px, 4vw, 48px) 48px; background: var(--bg);
         color: var(--text); font: 14px/1.5 -apple-system, "SF Pro Text", system-ui, sans-serif; }
  h1 { margin: 0 0 4px; font-size: 22px; font-weight: 650; letter-spacing: -0.01em; }
  .sub { color: var(--muted); margin: 0 0 24px; font-size: 13px; }
  .summary { display: grid; grid-template-columns: repeat(auto-fit, minmax(150px, 1fr));
             gap: 12px; margin-bottom: 24px; }
  .stat { background: var(--card); border: 1px solid var(--border); border-radius: 10px;
          padding: 14px 16px; display: flex; flex-direction: column; gap: 2px; }
  .stat span { font-size: 20px; font-weight: 650; }
  .stat small { color: var(--muted); font-size: 12px; }
  .grid { display: grid; grid-template-columns: repeat(auto-fit, minmax(280px, 1fr)); gap: 14px; }
  .card { background: var(--card); border: 1px solid var(--border); border-radius: 12px;
          padding: 16px 18px; }
  .card header { display: flex; align-items: center; gap: 8px; margin-bottom: 14px; }
  .card h2 { margin: 0; font-size: 15px; font-weight: 600; flex: 1; }
  .badge { font-size: 11px; font-weight: 600; letter-spacing: .04em; text-transform: uppercase;
           padding: 2px 7px; border-radius: 999px; border: 1px solid transparent; }
  .badge.ok { color: var(--ok); background: rgba(63,185,80,.12); }
  .badge.warn { color: var(--warn); background: rgba(210,153,34,.14); }
  .badge.bad { color: var(--bad); background: rgba(248,81,73,.14); }
  .badge.muted { color: var(--muted); background: rgba(139,152,169,.12); }
  .row { display: flex; align-items: center; gap: 10px; margin-top: 6px; }
  .label { width: 52px; color: var(--muted); font-size: 12px; }
  .bar { flex: 1; height: 8px; background: var(--line); border-radius: 999px; overflow: hidden; }
  .bar i { display: block; height: 100%; border-radius: 999px; }
  .bar i.ok { background: var(--ok); } .bar i.warn { background: var(--warn); }
  .bar i.bad { background: var(--bad); } .bar i.muted { background: var(--muted); }
  .value { width: 44px; text-align: right; font-variant-numeric: tabular-nums; font-weight: 600; }
  .value.ok { color: var(--ok); } .value.warn { color: var(--warn); }
  .value.bad { color: var(--bad); } .value.muted { color: var(--muted); }
  .note { margin: 4px 0 2px 62px; color: var(--muted); font-size: 12px; }
  footer { margin-top: 28px; color: var(--muted); font-size: 12px; line-height: 1.7; }
  code { background: var(--card); border: 1px solid var(--border); border-radius: 6px;
         padding: 1px 6px; color: var(--text); font: 12px/1.5 "SF Mono", Menlo, monospace; }
</style>
</head>
<body>
<h1>Квота Codex-аккаунтов</h1>
<p class="sub">Снимок на __GENERATED__ · остаток считается как 100 − использовано; источник — chatgpt.com/backend-api/wham/usage</p>
<section class="summary">__SUMMARY__</section>
<main class="grid">
__CARDS__
</main>
<footer>
  Обновить: <code>python3 scripts/ops/codex_quota.py</code> ·
  следить в цикле: <code>python3 scripts/ops/codex_quota.py --watch 300</code><br>
  Роутер ставит аккаунт на паузу при 95 % пятичасового окна, поэтому «soft-stop» — это его собственный предохранитель, а не отказ OpenAI.
</footer>
</body>
</html>
"""


def main():
    parser = argparse.ArgumentParser(description="Render the Codex quota tracker")
    parser.add_argument("--out", default="docs/codex-quota.html")
    parser.add_argument("--data-dir", default=None)
    parser.add_argument("--watch", type=int, default=0, metavar="SECONDS")
    parser.add_argument("--json", action="store_true")
    arguments = parser.parse_args()
    data_dir = data_dir_from(arguments.data_dir)

    while True:
        accounts = collect(data_dir)
        generated = time.time()
        if arguments.json:
            print(json.dumps(accounts, ensure_ascii=False, indent=2))
            return 0
        html = render(accounts, generated, arguments.watch or None)
        out = os.path.abspath(arguments.out)
        os.makedirs(os.path.dirname(out), exist_ok=True)
        with open(out, "w", encoding="utf-8") as handle:
            handle.write(html)
        for account in accounts:
            used = account.get("primary_used")
            weekly = account.get("secondary_used")
            print(
                "%-12s 5h %-4s неделя %-4s %s"
                % (
                    account["name"],
                    "—" if used is None else "%d%%" % remaining(used),
                    "—" if weekly is None else "%d%%" % remaining(weekly),
                    account["state"],
                )
            )
        print("written: " + out)
        if not arguments.watch:
            return 0
        time.sleep(max(30, arguments.watch))


if __name__ == "__main__":
    sys.exit(main())
