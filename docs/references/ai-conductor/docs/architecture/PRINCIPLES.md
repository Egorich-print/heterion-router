# Architecture Principles

These principles guide all design decisions and code reviews. Proposals that violate them require an ADR explaining why.

---

## 1. SQLite — Source of Truth

SQLite databases are the canonical data stores. Markdown files and other formats are **derived exports**, never imported. No bidirectional sync.

- Sessions: `data/sessions.db` → exports to `data/sessions/YYYY/MM/*.md`
- Workflow runs: `data/runs.db` → exports to `data/runs/YYYY/MM/*.md`
- Models/metrics: `data/models.db`

## 2. EventBus — Single Runtime Event Channel

All runtime events flow through `tokio::sync::broadcast` via `EventBus`. No ad-hoc `emit()`, no dedicated per-mode channels.

- Producers: `UnifiedRuntime`, `Swarm`, `RoundTable`, `MissionRuntime`
- Consumers: Tauri `start_event_stream()`, `PersistenceWorkflow`, `Timeline`
- Event format: `WorkflowEventEnvelope { kind, event }`

## 3. Workflow → Conductor.execute()

Every execution mode — even Chat — passes through `Conductor.execute(WorkflowConfig)`. This guarantees:

- Automatic `WorkflowStarted` / `WorkflowCompleted` events
- CancellationToken wired for every mode
- Unified logging and metrics

## 4. UI ↔ Conductor via Tauri Commands

The frontend never calls `UnifiedRuntime`, `Swarm`, or `RoundTable` directly. All interaction goes through Tauri commands → `AppState.conductor`.

## 5. Cancellation — Single CancellationToken

One `CancellationToken` (shared between `Conductor` and `UnifiedRuntime` via `Arc`) controls abort for ALL modes. `cancel.cancel()` stops Chat, Swarm, Debate, Mission, and Agent loops simultaneously.

## 6. New Modes via WorkflowConfig

Adding a new execution mode requires only:
1. A new `WorkflowConfig` variant
2. A new `WorkflowOutput` variant
3. A dispatch arm in `Conductor::dispatch()`
4. A `WorkflowKind` value

No changes to `EventBus`, `CancellationToken`, or Tauri layer needed.

## 7. Session and Workflow — Separate Entities

| Concept | Store | Lifetime | Purpose |
|---------|-------|----------|---------|
| Session | `SessionStorage` | Cross-session | User chat history, messages, titles |
| WorkflowRun | `WorkflowRunStorage` | Per-execution | Events, metrics, duration, errors |

A `WorkflowRun` of `kind = Chat` may reference a `Session`, but they are independent.
