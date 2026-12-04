# Conductor — Project Documentation

## Reading Order

| Step | Document | Purpose |
|------|----------|---------|
| 0 | `SYSTEM_PROMPT.md` | Initial system prompt — paste this to a new AI session |
| 1 | `CURRENT_SPRINT.md` | Current engineering goal and priorities |
| 2 | `PROJECT_STATE.md` | Current implementation snapshot — what exists, what is broken, what is next |
| 3 | `PLANNED_ARCHITECTURE.md` | Target architecture — how the system should work after all planned work |
| 4 | `ARCHITECTURE_DECISIONS.md` | Architectural rationale and decision history |

---

## Document Lifecycle

| Document | Changes When | Rule |
|----------|-------------|------|
| `CURRENT_SPRINT.md` | After each sprint | Reflects the active milestone |
| `PROJECT_STATE.md` | After each major implementation | Must match the source code |
| `PLANNED_ARCHITECTURE.md` | When long-term architecture changes | Never describes temporary workarounds |
| `ARCHITECTURE_DECISIONS.md` | When a new decision is made | Append-only; never modify past entries |

---

## Source of Truth Rules

1. **Source code has priority over documentation.** If the implementation contradicts the documentation, trust the source code.
2. **Documentation must catch up.** When a discrepancy is found, explain it and update the relevant document.
3. **No planned feature is described as implemented.** `PLANNED_ARCHITECTURE` describes the target; `PROJECT_STATE` describes reality.
4. **Uncertainty is marked explicitly.** If a document is uncertain about something, it says so.

---

## Workflow After Implementation

```
Implementation
  ↓
tests pass (cargo check, cargo test, cargo clippy, npm run build)
  ↓
Update PROJECT_STATE.md (reflect what changed)
  ↓
Update CURRENT_SPRINT.md (update progress, next steps)
  ↓
Commit
```

## Workflow After Architecture Change

```
Design decision
  ↓
Update PLANNED_ARCHITECTURE.md
  ↓
Append ARCHITECTURE_DECISIONS.md (new ADR)
  ↓
Implementation
```

## Key Subsystems

| Subsystem | Location | Description |
|-----------|----------|-------------|
| LLM Runtime | `runtime/` | UnifiedRuntime + EventBus + ToolRegistry |
| Router | `router/` | Model selection and routing |
| Provider Manager | `provider_manager.rs` | Provider registry |
| Permission Manager | `permission/` | Centralized permission checks (NEW) |
| Developer Tools | `tools/` | FileSystemTool, ShellRuntime, GitTool (NEW) |
| Conductor | `conductor/` | Central orchestrator facade |