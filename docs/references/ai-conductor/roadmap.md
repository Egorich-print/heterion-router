# AI Conductor — Roadmap

## Status: Architecture Foundation Complete ✅

All P0-P3 phases completed. The project has transitioned from a set of isolated execution modes to a unified Workflow Execution Framework.

## Completed Phases

### P0 — Critical
| Phase | Description | Key files |
|-------|-------------|-----------|
| **1** — Unicode/Emoji | `\uXXXX` → `{'\uXXXX'}` in Svelte templates | `App.svelte`, `ChatView.svelte` |
| **2** — Lazy sessions | No session created until first message sent | `App.svelte` |
| **3** — Chat opening | `$effect` loads messages on sidebar click | `ChatView.svelte` |
| **E** — Ollama memory | `keep_alive`, model-level tracking, preemptive unload | `ollama.rs`, `models.rs` |
| **B** — Mission planner | Mission uses `AgentPlanner::plan_and_execute()` | `ChatView.svelte`, `planner.rs` |

### P1 — High
| Phase | Description | Key files |
|-------|-------------|-----------|
| **4** — Layout/CSS | Flex layout, responsive input-row, clean `#app` | `app.css`, `App.svelte`, `ChatView.svelte` |
| **5** — Svelte 5 reactivity | `messages = messages` → `[...messages]` | `ChatView.svelte` |
| **A** — AUTO double-save | Rust-only session save, preserve system msgs | `chat.rs`, `app.rs` |

### P2 — Medium
| Phase | Description | Key files |
|-------|-------------|-----------|
| **6** — OmniRoute | `LiteLLMProvider` → `OpenAICompatibleProvider` | `config.rs`, `conductor/mod.rs`, `litellm.rs` |
| **D1** — DEBATE profiles | Virtual profiles ("auto", "quality") for debate participants | `ChatView.svelte`, `round_table/mod.rs` |
| **C** — SWARM abort | CancellationToken check in execute loop | `swarm/mod.rs` |
| **D2-4** — DEBATE streaming | Round-level events on EventBus with `WorkflowKind::Debate` | `round_table/mod.rs` |

### P3 — Lower
| Phase | Description | Key files |
|-------|-------------|-----------|
| **7** — MD sessions | Auto-export `.md` files parallel to SQLite (`data/sessions/YYYY/MM/`) | `session.rs`, `conductor/mod.rs` |
| **8** — Tauri capabilities | `fs`, `shell`, `dialog`, `opener` plugins + `TerminalService` | `app.rs`, `terminal.rs`, `tauri.conf.json` |

## New Architecture (Post-Roadmap)

### Workflow Execution Framework

```
Conductor.execute(WorkflowConfig)
├── publish(WorkflowStarted)
├── dispatch to mode-specific implementation
│   ├── Chat      → Conductor::chat_with_tools()
│   ├── Swarm     → Swarm::plan() + execute()
│   ├── Debate    → RoundTable::discuss()
│   ├── Mission   → MissionRuntime::start()
│   └── Plan      → AgentPlanner::plan_and_execute()
└── publish(WorkflowCompleted)
```

**Key types:**
| Type | Location | Purpose |
|------|----------|---------|
| `WorkflowConfig` | `conductor/execution.rs` | Unified entry-point enum |
| `WorkflowOutput` | `conductor/execution.rs` | Unified output enum |
| `WorkflowKind` | `events.rs` | Discriminator: Chat/Swarm/Debate/Mission/Plan |
| `WorkflowEventEnvelope` | `events.rs` | Wraps `WorkflowEvent` with `kind` for routing |
| `CancellationToken` | `events.rs` | Unified abort primitive |
| `EventBus` | `runtime/context.rs` | Broadcasts `WorkflowEventEnvelope` |
| `TerminalService` | Tauri `terminal.rs` | Abstract terminal (shell-backed, swappable for PTY) |

### Event Flow

```
Implementation         →  EventBus  →  Tauri Emitter  →  Frontend
exec_llm(kind)         →  envelope  →  JSON            →  filter by kind
Swarm::execute()       →  events
RoundTable::discuss()  →  events
```

All modes stream via the same pipeline — no per-mode streaming code.

### CancellationToken — Single Source of Truth

```
Conductor.cancel         ←── cancel() / reset()
    ↓ (same Arc)
UnifiedRuntime.cancel    ←── checked in exec_llm_stream_inner
    ↓ (same Arc)
Swarm, Debate, Mission   ←── checked in execute loops
    ↓ (same Arc)
AgentRuntime.cancel      ←── checked in agent loop
```

### File Structure

```
orchestrator/src/
├── events.rs              ← WorkflowKind, WorkflowEvent, CancellationToken
├── conductor/
│   ├── execution.rs       ← WorkflowConfig, WorkflowOutput, execute()
│   ├── chat.rs            ← chat(), chat_with_tools(), swarm(), round_table()
│   └── mod.rs             ← Conductor struct
├── round_table/mod.rs     ← RoundTable::discuss() (Debate)
├── swarm/mod.rs           ← Swarm (DAG execution)
├── mission.rs             ← MissionRuntime, MissionStorage
├── runtime/
│   ├── context.rs         ← EventBus, ExecutionContext
│   ├── runtime.rs         ← UnifiedRuntime (exec_llm, execute)
│   └── agent.rs           ← AgentRuntime
├── session.rs             ← SessionStorage (SQLite + .md export)
└── planner.rs             ← AgentPlanner

conductor-tauri/src-tauri/src/
├── app.rs                 ← All Tauri commands + AppState
├── terminal.rs            ← TerminalService abstraction
└── mindmap.rs             ← Project dependency graph scanner
```

## Next: New Subsystems (v3)

### 1. Workspace
```
Workspace { id, root, git, settings, indexes }
```
Multi-project support with `workspace_root` from AppState.

### 2. Workflow Timeline
Visual timeline from persisted `WorkflowEventEnvelope` events — per-mode transparency.

### 3. Persistence Workflow
```
WorkflowRun → WorkflowEvents → Metrics → Duration → Errors
```
Stored in SQLite, replayable, exportable to Markdown.

### 4. Providers as Plugins
```
ProviderRegistry → register() → capabilities() → health() → routing()
```
New LLM providers without Conductor changes.
