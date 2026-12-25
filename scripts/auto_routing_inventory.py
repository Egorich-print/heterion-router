import json, csv, os, shutil
from collections import Counter

SRC = "/Users/egorich/Documents/Netac-recovery/Projects/heterion-router"
WT  = "/Users/egorich/Documents/Netac-recovery/Projects/heterion-router-auto-routing"
RUN = WT + "/docs/research/auto-routing-mcode/run-2026-12-23"

def copytree(a, b):
    if os.path.isdir(a):
        os.makedirs(b, exist_ok=True)
        shutil.copytree(a, b, dirs_exist_ok=True)
def copyfile(a, b):
    if os.path.isfile(a):
        os.makedirs(os.path.dirname(b), exist_ok=True)
        shutil.copy2(a, b)

copytree(SRC + "/docs/research/intelligence", WT + "/docs/research/intelligence")
copytree(SRC + "/docs/research/auto-routing-mcode", WT + "/docs/research/auto-routing-mcode")
copytree(SRC + "/scripts/intelligence", WT + "/scripts/intelligence")
copyfile(SRC + "/docs/model-roster.md", WT + "/docs/model-roster.md")
copyfile(SRC + "/docs/PLAN-2026-12-AUTO-INTELLIGENCE.md", WT + "/docs/PLAN-2026-12-AUTO-INTELLIGENCE.md")
os.makedirs(RUN, exist_ok=True)

reg = json.load(open(WT + "/crates/heterion-router-providers/registry.json"))
aa = [json.loads(l) for l in open(WT + "/docs/research/intelligence/snapshots/2026-12-15-ratings-aa-leaderboard.jsonl") if l.strip()]
aliases = json.load(open(WT + "/docs/research/intelligence/aliases.json"))
aa_by_slug = {r["aa_slug"]: r for r in aa}
aa_pair = set(); aa_rows_by_pair = {}
for r in aa:
    p = r.get("provider", ""); m = r.get("model_id", "")
    aa_pair.add((p, m)); aa_rows_by_pair[(p, m)] = r
aa_base = set((r.get("model_id") or "").lower() for r in aa)
cov = set(aliases.get("coverage_required", []))
aa_map = aliases.get("aa", {})

CURATED = {("gemini","gemini-3-flash-preview"),("agentrouter","gpt-5.6-sol"),("agentrouter","gpt-6.1-sol"),
           ("mistral","codestral-latest"),("gemini","gemma-4-26b-a4b-it"),("gemini","gemini-3.5-flash-lite"),
           ("gemini","gemini-3.1-flash-lite"),("heterion-local","default")}

def classify(pid, mid, key):
    slug = aa_map.get(key)
    if slug and slug in aa_by_slug:
        aar = aa_by_slug[slug]; aa_mid = (aar.get("model_id") or "").lower()
        if aa_mid == mid.lower() or aa_mid.endswith("/" + mid.lower()) or (mid.lower() and mid.lower() in aa_mid):
            return "exact", aar
        return "indirect", aar
    if (pid, mid) in aa_pair:
        return "exact", aa_rows_by_pair[(pid, mid)]
    base = mid.lower()
    if base:
        for r in aa:
            am = (r.get("model_id") or "").lower()
            if am and (base in am or am.endswith("/" + base)):
                return "indirect", r
    return "not_found", None

rows = []
for entry in reg:
    pid = entry.get("id", "")
    for m in entry.get("models", []):
        mid = m.get("id", ""); key = f"{pid}/{mid}"
        is_cur = (pid, mid) in CURATED; in_cov = key in cov
        status, aar = classify(pid, mid, key)
        rows.append({"provider": pid, "model": mid, "route_key": key,
            "curated": int(is_cur), "coverage_required": int(in_cov),
            "aa_slug": (aa_map.get(key) or ""),
            "aa_general": (aar.get("general") if aar and aar.get("general") is not None else ""),
            "evidence_class": (aar.get("evidence_class") if aar else ""),
            "confidence": (aar.get("confidence") if aar else ""),
            "aa_model_id": (aar.get("model_id") if aar else ""),
            "aa_provider": (aar.get("provider") if aar else ""),
            "evidence_status": status,
            "source_url": (aar.get("source_url") if aar else ""),
            "as_of": (aar.get("as_of") if aar else "")})

cols = ["provider","model","route_key","curated","coverage_required","aa_slug","aa_general","evidence_class","confidence","aa_model_id","aa_provider","evidence_status","source_url","as_of"]
with open(RUN + "/catalog-evidence.tsv", "w", newline="") as f:
    w = csv.DictWriter(f, fieldnames=cols, delimiter="\t"); w.writeheader()
    for r in rows: w.writerow(r)

curated_rows = [r for r in rows if r["curated"]]
cov_rows = [r for r in rows if r["coverage_required"]]
def st(rs): return dict(Counter(r["evidence_status"] for r in rs))
def detail(rs): return [{"route_key": r["route_key"], "status": r["evidence_status"], "aa_general": r["aa_general"], "aa_model_id": r["aa_model_id"]} for r in rs]

summary = {"total_providers": len(reg), "total_registry_models": len(rows),
  "aa_snapshot_rows": len(aa), "aa_slugs_mapped_from_registry": len(aa_map),
  "evidence_status_all": st(rows), "curated_count": len(curated_rows), "curated_status": st(curated_rows),
  "curated_detail": detail(curated_rows), "coverage_required_count": len(cov_rows), "coverage_status": st(cov_rows),
  "coverage_detail": detail(cov_rows)}
print("JSON_SUMMARY:" + json.dumps(summary, ensure_ascii=False))