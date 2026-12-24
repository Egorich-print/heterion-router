import json, os
RUN = os.path.dirname(os.path.abspath(__file__))

# CostClass order (auto_intelligence.rs): Free < Subscription < Metered < Unknown
COST_ORDER = {"Free": 0, "Subscription": 1, "Metered": 2, "Unknown": 3}

# TaskDemand primary-dimension minimums (docs/research/intelligence/tasks.json).
# Proxy assumption: AA 'general' index stands in for the primary-dimension score.
DEMANDS = {
  "mechanical": None,  # no required_scores -> all pass
  "io": ("general", 20),
  "edit": ("coding", 25),
  "test": ("coding", 30),
  "debug": ("coding", 45),
  "design": ("general", 55),
  "review": ("general", 45),
  "vision": ("general", 20),
  "general": None,
}

# Shortlist: route_key, cost_class, reserve, priority, request_cost($/M est), aa_general proxy, evidence_status
SHORTLIST = [
  ("gemini/gemini-3-flash-preview", "Metered", False, 300, None, None, "not_found"),
  ("agentrouter/gpt-5.6-sol", "Metered", False, 290, None, None, "not_found"),
  ("agentrouter/gpt-6.1-sol", "Metered", False, 280, None, None, "not_found"),
  ("mistral/codestral-latest", "Metered", False, 200, None, None, "not_found"),
  ("gemini/gemma-4-26b-a4b-it", "Metered", False, 190, None, None, "not_found"),
  ("gemini/gemini-3.5-flash-lite", "Metered", False, 100, None, 12, "indirect"),
  ("gemini/gemini-3.1-flash-lite", "Metered", False, 90, None, None, "not_found"),
  ("deepseek/deepseek-v4-pro", "Metered", False, 50, None, 23, "exact"),
  ("deepseek/deepseek-v4-flash", "Metered", False, 50, None, None, "not_found"),
  ("opencode-free/deepseek-v4.1-flash-free", "Free", False, 50, 0.0, None, "not_found"),
  ("mixlayer/qwen/qwen3.5-4b-free", "Free", False, 50, 0.0, None, "not_found"),
  ("anthropic/claude-fable-5-1", "Metered", False, 50, 20.0, None, "not_found"),
  ("heterion-local/default", "Subscription", True, 50, 0.0, 25, "indirect"),
]

# Best-fixed-per-class (roster.json + tasks.json + AGENTS.md; estimate-marked).
BEST_FIXED = {
  "mechanical": "mixlayer/qwen/qwen3.5-4b-free",
  "io": "opencode-free/deepseek-v4.1-flash-free",
  "edit": "mistral/codestral-latest",
  "test": "mistral/codestral-latest",
  "debug": "agentrouter/gpt-6.1-sol",
  "design": "agentrouter/gpt-6.1-sol",
  "review": "anthropic/claude-fable-5-1",
  "vision": "gemini/gemini-3-flash-preview",
  "general": "agentrouter/gpt-5.6-sol",
}

def gate(cls, cand):
    """B0 exclusion() proxy: required dimension must have a score >= minimum."""
    dem = DEMANDS[cls]
    if dem is None:
        return True
    dim, minimum = dem
    score = cand[5]  # aa_general proxy for the primary dimension
    return score is not None and score >= minimum

def b0_sort_key(cand):
    # reserve(False first) -> cost_class -> request_cost(None last, else asc) -> priority(desc) -> id
    return (cand[2], COST_ORDER[cand[1]],
            (1, 0) if cand[4] is None else (0, cand[4]),
            -cand[3], cand[0])

def replay(cls):
    eligible = [c for c in SHORTLIST if gate(cls, c)]
    if not eligible:
        return {"class": cls, "eligible": [], "b0": None, "b1": None, "oracle": None,
                "best_fixed": BEST_FIXED[cls], "coverage_gap": True}
    ranked = sorted(eligible, key=b0_sort_key)
    b0 = ranked[0][0]
    # B1: re-rank by evidence quality (aa_general desc) within the same cost_class group as B0.
    b0_cost = next(c[1] for c in eligible if c[0] == b0)
    same_group = [c for c in eligible if c[1] == b0_cost and c[5] is not None]
    b1 = b0
    if same_group:
        b1 = max(same_group, key=lambda c: (c[5], -COST_ORDER[c[1]], -c[3]))[0]
    scored = [c for c in eligible if c[5] is not None]
    oracle = max(scored, key=lambda c: c[5])[0] if scored else None
    return {"class": cls, "eligible": [c[0] for c in eligible], "b0": b0, "b1": b1,
            "oracle": oracle, "best_fixed": BEST_FIXED[cls], "coverage_gap": False,
            "n_eligible": len(eligible), "n_scored": len(scored)}

matrix = [replay(c) for c in DEMANDS]
print(json.dumps(matrix, indent=1, ensure_ascii=False))

# Coverage summary
n_gap = sum(1 for m in matrix if m["coverage_gap"])
b1_changes = sum(1 for m in matrix if not m["coverage_gap"] and m["b1"] != m["b0"])
print(f"\nSUMMARY classes_with_no_eligible={n_gap} b1_changes_pick={b1_changes} total_classes={len(matrix)}")
