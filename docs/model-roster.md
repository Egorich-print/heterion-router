# MCode agent roster — M4 baseline

**State (2026-12-12): no apply-ready input.** This file records plan recommendations and existing assignments; it is not an input file for `scripts/apply_agent_roster.py`.

## Apply and dry-run boundary

The CLI accepts only a non-empty JSON array whose records have exactly `agent, role, task_class, primary, fallback, effort, paid, rationale`, plus a separate required `--evidence` file in format 1. Evidence must provide exact route keys with cost class, supported effort, source, URL and date. The document at `docs/research/intelligence/roster.json` is deliberately a planning catalogue with `apply_ready: []`, `keep` and `recommendations`; it does not match that apply schema.

Dry-run is the CLI default, but it still validates its full input. It cannot run successfully without a non-empty confirmed roster and authorized evidence. No such snapshot is available, so there is no honest apply-ready dry-run to perform. Do not synthesize evidence or reshape this planning document to bypass validation. No real agent files were read or changed.

## Existing assignments to keep

The plan records these as current assignments. They are preserved verbatim as `leave_unchanged`, without asserting registry compatibility, route availability, price or supported effort:

| Agent | Existing assignment | Note |
| --- | --- | --- |
| code-runner | `custom_provider:heterion/mistral/codestral-latest` | Keep; not revalidated |
| deep-architect | `custom_provider:heterion/auto-subagent` | Existing combo; not a registry route claim |
| fast-vision | `gemini/gemini-3.1-flash-lite` | Keep; not revalidated |
| quick-scout | `auto-fast` | Existing combo; not a registry route claim |
| vision-reader | `ollama-cloud/gemma4:31b` | Keep; not revalidated |
| wide-vision | `gemini/gemini-3-flash-preview` | Keep; not revalidated |
| mavis | current default | No change proposed |

## Recommendations and holds

The JSON records plan proposals separately from current assignments. One free DeepSeek V4.1 Flash candidate for `quick-scout` is listed as recommendation-only, citing only the plan's existing AA note. It is not apply-ready: no authorized route-evidence record establishes exact cost class and supported effort. Other candidates remain `hold` with unknown fields as `null`. There are no new benchmark, price, availability or effort assertions.

Plan §5's paid alternatives remain TBD. No paid route is enabled or recommended for application; any future paid row must be backed by exact route evidence plus an explicit positive budget and allowlist entry.

## Validation scope

Task classes in the catalogue are limited to keys in `docs/research/intelligence/tasks.json`. The JSON structure was checked offline. No commit, push, restart, network action, secret access, real-agent apply, or write outside the two M4 document paths was performed.
