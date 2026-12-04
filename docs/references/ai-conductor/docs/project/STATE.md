# PROJECT STATE — Conductor

> **Purpose**: Implementation snapshot. Describes ONLY what actually exists in the current repository.
> **Audience**: Developers and AI sessions working on the current codebase.
> **Changes**: Updated whenever code changes. Never describe planned features as implemented.

---

## Architecture Status

```
UnifiedRuntime      90%   — single execution engine, all providers wired, streaming works
Tool Runtime       100%   — ToolRegistry, 5 tools, PermissionManager, zero bypasses
Permissions        100%   — PermissionManager + RwLock config + SqlitePermissionStore
Router              70%   — scoring works, health/cost/latency data is still placeholder
Providers           80%   — 4 providers implemented (Ollama, LiteLLM, Groq, OpenRouter)
Frontend            60%   — all views functional, type mismatches fixed, layout not optimized
Android             90%   — builds pass with Gradle 8.14.3 + JDK 21, needs APK signing + icons
Agent Loop          20%   — ToolRegistry ready, but chat_with_tools() not wired to streaming yet
Documentation       80%   — ADR-012, ADR-013, PLANNED_ARCHITECTURE, PROJECT_STATE, CURRENT_SPRINT
Integration Tests    5%   — 6 unit tests in planner.rs, zero integration tests
```

---

## 1. Repository Overview

### Top-Level Structure

```
ai-workstation/
├── Cargo.toml                      # Workspace root (empty — members: orchestrator, conductor-tauri)
├── PROJECT_STATE.md                # Previous state document (superseded by docs/*)
├── BETA_CHECKLIST.md               # Beta stabilization tracker
├── config.toml.example             # Example configuration
├── README.md                       # Project README
│
├── orchestrator/                   # Rust library (conductor-core) + HTTP server binary
├── conductor-tauri/                # Tauri v2 desktop application (Svelte frontend)
├── docs/                           # Canonical documentation (this directory)
├── knowledge/                      # SQLite databases (runtime data)
├── scripts/                        # Build and utility scripts
├── litellm/                        # LiteLLM proxy config (external dependency)
├── logs/                           # Runtime logs
├── memory/                         # AI session memory
│
├── .github/                        # GitHub Actions CI
├── .opencode/                      # OpenCode AI configuration
└── target/                         # Rust build artifacts
```

### Rust Backend (orchestrator/src/)

| File | Lines | Purpose |
|------|-------|---------|
| `lib.rs` | 20 | Module declarations (20 modules) |
| `main.rs` | 44 | Standalone axum HTTP server |
| `config.rs` | 83 | AppConfig, LiteLLMConfig, ProviderKey |
| `events.rs` | 307 | WorkflowEvent enum (14 variants), factory methods |
| `policy.rs` | 192 | Profile struct (12 named profiles) |
| `planner.rs` | 479 | AgentPlanner, JSON extraction, 6 unit tests |
| `session.rs` | 367 | Session, SessionManager, SessionStorage |
| `provider_manager.rs` | 161 | ProviderManager, DashboardSnapshot, ProviderStatus |
| `mission.rs` | 320 | MissionRuntime, MissionStorage, MissionHandle |
| `ollama.rs` | 259 | Ollama provider (local, HTTP API) |
| `litellm.rs` | 276 | LiteLLM provider (proxy, SSE) |
| `openai_compat.rs` | 317 | OpenAI-compatible provider (Groq, OpenRouter) |

### Backend Subsystems (orchestrator/src/)

| Directory | Files | Purpose |
|-----------|-------|---------|
| `traits/` | 3 | Provider, CapabilitySource traits |
| `runtime/` | 5 | UnifiedRuntime, ExecutionContext, Workflow types, tools |
| `router/` | 3 | Router, RoutingDecision, RoutingExplanation |
| `conductor/` | 5 | Conductor, chat, missions, models, routing |
| `api/` | 2 | Axum HTTP server, OpenAI-compatible API |
| `health/` | 1 | HealthMonitor, ModelHealth |
| `metrics/` | 2 | MetricsStore trait, SqliteMetricsStore |
| `knowledge/` | 2 | ModelsDB (SQLite model registry) |
| `swarm/` | 1 | Swarm runtime (DAG-based parallel executor) |
| `round_table/` | 1 | RoundTable (multi-model debate) |
| `permission/` | 3 | PermissionManager, PermissionConfig, SqlitePermissionStore |
| `tools/` | 5 | Unified Tool trait, FileSystemTool, ShellRuntime, GitTool, SearchTool |

### Frontend (conductor-tauri/src/)

| File | Lines | Purpose |
|------|-------|---------|
| `App.svelte` | 632 | Root component, router, all views except Chat |
| `app.css` | — | Tron: Legacy theme (global styles) |
| `main.js` | — | Svelte app entry point |
| `lib/api.js` | 145 | Tauri invoke wrappers (~30 functions) |
| `lib/ChatView.svelte` | 706 | Main chat interface, streaming, 4 modes |
| `lib/Markdown.svelte` | — | Markdown renderer with syntax highlighting |
| `lib/ModeSelector.svelte` | — | Horizontal pill slider for mode selection |
| `lib/StepTimeline.svelte` | — | Live execution step visualization |
| `lib/SwarmTree.svelte` | — | Swarm execution tree visualization |
| `lib/WorkflowDag.svelte` | — | Workflow DAG for missions |
| `lib/MindMapView.svelte` | 172 | Force-directed project structure graph |

### Tauri Backend (conductor-tauri/src-tauri/src/)

| File | Lines | Purpose |
|------|-------|---------|
| `main.rs` | 3 | Entry point |
| `lib.rs` | 7 | Crate root with mobile_entry_point |
| `app.rs` | 585 | All Tauri commands (~40 handlers) |
| `mindmap.rs` | 208 | Project scanner for Build Mode |

### Dependencies

**Rust (orchestrator/Cargo.toml)**: tokio, reqwest (rustls-tls), serde, serde_json, toml, anyhow, tracing, tracing-subscriber, uuid, axum, futures, rusqlite (bundled), async-trait, chrono, async-stream, tokio-stream, dirs-next, indexmap

**Rust (conductor-tauri/Cargo.toml)**: conductor-core, tauri v2, serde, serde_json, tokio, tracing-subscriber, futures

**Frontend (package.json)**: Svelte 5, Vite 6, @tauri-apps/api, marked, highlight.js

---

## 2. Runtime (Current)

### Current Design

`UnifiedRuntime` is a single execution engine that ALSO owns a provider list and does its own model resolution. This contradicts the planned architecture where Runtime delegates provider selection to the Router.

```rust
pub struct UnifiedRuntime {
    providers: Vec<(ProviderId, Arc<dyn Provider>)>,  // Duplicated from ProviderManager
    pub tool_registry: Arc<ToolRegistry>,
    pub router: Option<Arc<Router>>,
    pub store: Option<Arc<dyn MetricsStore>>,
    pub event_bus: Arc<EventBus>,
    pub(crate) abort_flag: Arc<AtomicBool>,
    pub health: Option<Arc<RwLock<HashMap<String, ModelHealth>>>>,
}
```

### Current Startup Flow

1. `Conductor::new(cfg)` is called (monolith ~200 lines)
2. `resolve_data_dir()` — checks cwd → exe dir → user data dir → cwd/`.`
3. `ModelsDB::open()` called **3 times** on the same file:
   - Line 64: result **discarded** (`let _models_db = ...`)
   - Line 107: used as `CapabilitySource` for Router
   - Line 172: used for Ollama unload loop
4. `SqliteMetricsStore::open()` called **1 time** on the same file (line 139)
5. 4 providers created: Ollama (always), LiteLLM (always), Groq (if API key set), OpenRouter (if API key set)
6. Providers stored as `Vec<(String, SharedProvider)>` — this Vec is **cloned 3 times**
7. ProviderManager registered with cloned references
8. `UnifiedRuntime::new(providers.clone(), ...)` — receives a clone
9. `HealthMonitor::new(providers.clone())` — receives a clone
10. Background health check loop (30s interval)
11. Ollama unload loop (checking every 300s, unload models unused for 10+ minutes)

### Current Execution Flow

```
execute(workflow, ctx, start_at)
  → iterate workflow nodes in dependency order
  → for LLM nodes:
    → exec_llm(model, messages, ctx)
      → resolve_model(model, providers, router) — parses "provider/model"
      → exec_llm_stream_inner() → provider.call_stream()
      → retry up to 3 times (exponential backoff: 0.5s, 1s, 2s capped at 30s)
      → fallback to alternative providers with same model name
      → fallback to alternative profiles (balanced, quality, fast, vision, local, coding)
      → record_usage() to MetricsStore
  → for Tool nodes: call_tool() via ToolRegistry
  → for Parallel nodes: providers.first() — BYPASSES ROUTER
  → for Conditional nodes: evaluate variable
  → for AskUser nodes: pause for input
  → for Finish nodes: return result
```

### Current Shutdown
No explicit shutdown. Tokio tasks dropped when process exits. SQLite connections closed on Drop.

### Current Streaming
```
Provider.call_stream() → yields ModelStreamEvent
  → wrapped in EventBus events (LlmToken)
  → EventBus → Tauri emit("stream-token") → Frontend appends to message
```

### Current Cancellation
- `AtomicBool` abort flag in Conductor
- Checked in streaming loop between tokens (every 200ms timeout)
- `abort_stream()` Tauri command sets flag

### Current Model Resolution
```rust
fn resolve_model(model, providers, router) -> Option<ResolvedProvider> {
    // If model is a virtual name (auto, fast, balanced, etc.):
    //   Try Router.route_with_profile()
    //   If Router fails: providers.first() — BYPASS
    // If model is "provider/model":
    //   Find matching provider in Vec
}
```

### Known Issues
- `exec_parallel()` uses `providers.first()` instead of Router (`runtime.rs:425`)
- `resolve_model()` fallback uses `providers.first()` (`runtime.rs:939`)
- `exec_llm_node()` sets `cost_usd: 0.0`, `input_tokens: 0` (`runtime.rs:322-325`)
- Budget checked before nodes but NOT inside retry loops

---

## 3. Providers (Current)

### Implemented Providers

| Provider | File | Type | Streaming | Cost | Auth | 429 Handling | List Models |
|----------|------|------|-----------|------|------|-------------|-------------|
| Ollama | `ollama.rs` | Local HTTP | JSON lines | Free | None | No | `GET /api/tags` |
| LiteLLM | `litellm.rs` | Proxy HTTP | SSE | Varies | Bearer token | No | `GET /model/info` |
| Groq | `openai_compat.rs` | Cloud (OpenAI-compat) | SSE | Paid | Bearer token | **Yes** (Retry-After header) | Hardcoded list |
| OpenRouter | `openai_compat.rs` | Cloud (OpenAI-compat) | SSE | Paid | Bearer token | **Yes** | Hardcoded list |

### Planned Providers (ProviderId exists, NO implementation)

| ProviderId Constant | Location | Status |
|--------------------|----------|--------|
| `ProviderId::ANTHROPIC` | `traits/provider.rs:14` | Not implemented |
| `ProviderId::GEMINI` | `traits/provider.rs:15` | Not implemented |
| `ProviderId::OPENAI` | `traits/provider.rs:16` | Not implemented (covered by openai_compat.rs) |

### Current Limitations
- No provider computes or returns `cost_usd` to the Runtime
- Only OpenAICompatibleProvider handles 429 rate limits (via `Retry-After` header)
- Only Ollama supports `unload_model()` (keep_alive=0)
- Hardcoded model lists for Groq and OpenRouter (lines 75-93 of conductor/mod.rs)
- All providers report `is_loaded: is_online` — no real load tracking

---

## 4. Router (Current)

### Current Implementation

```rust
pub struct Router {
    source: Box<dyn CapabilitySource>,  // ModelsDB
}
```

### Current Scoring
```
1. Classify task text into TaskProfile (keyword-based, lines 209-258)
2. ScoreModels() — dot product of required_scores × model.scores
3. ApplyHardFilters — boolean flags (vision, tool_calling, etc.)
4. FilterByProvider — match provider prefix
5. Return top choice + 3 alternatives
```

### Hardcoded Values (Verified in Source)

| Location | Field | Value | Impact |
|----------|-------|-------|--------|
| `router/explain.rs:18` | `latency_ms` | `0.0` | No real latency in explanations |
| `router/explain.rs:19` | `cost` | `0.0` | No real cost in explanations |
| `router/explain.rs:23` | `confidence` | `(score * 100).min(99) / 100` | Synthetic confidence |
| `router/explain.rs:24` | `reason` | `vec!["Profile: ..."]` | No factor breakdown |
| `router/mod.rs:99-100` | `latency_ms`, `cost` | `0.0` | No real data in profile routing |
| `router/mod.rs:151-152` | `latency_ms`, `cost` | `0.0` | No real data in task routing |

### Router Bypasses (Verified in Source)

| Location | Code | Why It Bypasses |
|----------|------|-----------------|
| `runtime/runtime.rs:425` | `providers.first()` | `exec_parallel()` never calls Router |
| `runtime/runtime.rs:939` | `providers.first()` | `resolve_model()` fallback when Router returns poor result |
| `api/openai.rs:75` | `state.providers.first()` | `resolve_virtual_model()` fallback when Router returns "unknown" |

### Task Classification (Keyword-Based, Not LLM-Based)
```
"code", "rust", "python", "function", "refactor" → coding profile
"vision", "image", "screenshot" → vision profile
"math", "logic", "complex" → reasoning profile
"write", "draft", "creative" → creativity profile
"summarize", "explain", "quick" → speed profile
else → general profile
```

### Missing vs Planned
| Feature | Planned | Current | Gap |
|---------|---------|---------|-----|
| Real latency data | Router 2.0 | `latency_ms: 0.0` | HIGH |
| Real cost data | Router 2.0 | `cost: 0.0` | HIGH |
| Health in scoring | Router 2.0 | Not read | HIGH |
| Weighted configurable scoring | Router 2.0 | Only dot product | HIGH |
| Factor breakdown | Router 2.0 | `reason: vec!["Profile: ..."]` | HIGH |
| Context window validation | Router 2.0 | Not checked | MEDIUM |
| Benchmark database | Router 2.0 | Only seed scores | HIGH |
| Policy engine | Future | Only named profiles | HIGH |

---

## 5. Metrics (Current)

### Current Metrics Collection

| Function | Called From | Records | SQLite Table |
|----------|-------------|---------|-------------|
| `record_usage(model_id, success, duration_ms, tokens)` | `runtime.rs` (after every LLM call, lines 608-611, 622-624, etc.) | Success, duration, total tokens | `model_metrics` (overwrites) |
| `record_usage_detailed(...)` | **ZERO callers** | Full detail with cost | `usage_records` + `model_metrics` |
| `get_usage_records()` | Dashboard | Read-only | `usage_records` |
| `get_usage_summary()` | Dashboard | Read-only | Aggregation query |
| `get_usage_summary_total()` | Dashboard | Read-only | `CostDashboard` |

### What Is Placeholder

| Field | Value in Code | Location | Why |
|-------|--------------|----------|-----|
| `cost_usd` | `0.0` | `runtime.rs:325` | Model price never looked up at call time |
| `input_tokens` | `0` | `runtime.rs:323` | Tokens returned by provider but not propagated to NodeResult |
| `output_tokens` | `tokens as u32` | `runtime.rs:324` | Set to total tokens, not output-only |

### What Is Missing
- `record_usage_detailed()` has zero callers in the entire codebase
- Model prices from `ModelsDB` are never read at call time
- Per-node cost in workflows (all nodes show `cost_usd: 0.0`)
- Cost per session or per conversation

---

## 6. Health (Current)

### Current Health Flow

```
HealthMonitor.check_all() — called every 30 seconds
  → for (model_id, provider) in self.providers:
    → provider.health() → bool
    → ModelHealth {
        model_id: provider_id,  // e.g., "ollama", "groq" — NOT "ollama/qwen3:8b"
        is_online: health_bool,
        is_loaded: health_bool,  // same as is_online
        latency_ms: 0.0,        // always 0
        speed_tok_per_sec: 0.0, // always 0
        last_checked: now(),
        error_rate: 0.0 or 1.0,
    }
  → SQLite persistence ATTEMPTED only if model_id.contains('/')
    → "ollama".contains('/') = FALSE → NEVER PERSISTED
  → results stored in Arc<RwLock<HashMap>> (in-memory only)
```

### Where Health Is Lost

The guard at `health/mod.rs:61` is intended to prevent persisting bare provider IDs (without model names), but since `HealthMonitor` is initialized with provider IDs as model IDs, **all health data silently fails to persist**.

```rust
// health/mod.rs:47-50
for (model_id, provider) in &self.providers {
    // model_id = "ollama", "groq", etc. — no '/' in the string
    ...
    // health/mod.rs:61
    && model_id.contains('/')  // ALWAYS FALSE
    // → health entry is discarded, never written to SQLite
```

### Health In Router
Router currently does NOT read health data for scoring. The `latency_ms: 0.0` and `cost: 0.0` hardcodes in `router/explain.rs` confirm this.

### Health In Runtime
`UnifiedRuntime.is_provider_healthy()` (line 486) reads from the health map, but only for fallback decisions (Layer 2: alternative provider), not for initial model selection.

---

## 7. Storage (Current)

### Current Databases (3 separate SQLite files)

| Database | Tables | Opened By | Lines in conductor/mod.rs |
|----------|--------|-----------|--------------------------|
| `knowledge/models.db` | `models`, `model_metrics`, `usage_records` | ModelsDB (3x) + SqliteMetricsStore (1x) | 64, 107, 139, 172 |
| `knowledge/missions.db` | `missions`, `checkpoints` | MissionStorage | 156-158 |
| `knowledge/sessions.db` | `sessions` | SessionStorage | 206-208 |

### Database Schema (models.db)

```sql
-- Created by ModelsDB::open() at knowledge/models.rs:17-62
CREATE TABLE IF NOT EXISTS models (
    id TEXT PRIMARY KEY,
    provider TEXT NOT NULL,
    litellm_name TEXT NOT NULL,
    size_gb REAL,
    parameters_b INTEGER,
    context_window INTEGER,
    input_price_per_1k REAL,
    output_price_per_1k REAL,
    is_local INTEGER NOT NULL DEFAULT 0,
    vision INTEGER NOT NULL DEFAULT 0,
    tool_calling INTEGER NOT NULL DEFAULT 0,
    json_mode INTEGER NOT NULL DEFAULT 0,
    streaming INTEGER NOT NULL DEFAULT 0,
    reasoning INTEGER NOT NULL DEFAULT 0,
    recommended_tasks TEXT NOT NULL DEFAULT '[]',
    scores TEXT NOT NULL DEFAULT '{}',
    created_at TEXT DEFAULT (datetime('now'))
);

CREATE TABLE IF NOT EXISTS model_metrics (
    model_id TEXT PRIMARY KEY REFERENCES models(id),
    speed_tok_per_sec REAL DEFAULT 0,
    latency_ms REAL DEFAULT 0,
    is_online INTEGER DEFAULT 0,
    is_loaded INTEGER DEFAULT 0,
    error_rate REAL DEFAULT 0,
    vram_mb INTEGER,
    last_used TEXT,
    last_benchmarked_at TEXT,
    benchmark_count INTEGER DEFAULT 0
);

CREATE TABLE IF NOT EXISTS usage_records (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    model_id TEXT NOT NULL REFERENCES models(id),
    timestamp TEXT NOT NULL DEFAULT (datetime('now')),
    tokens_input INTEGER DEFAULT 0,
    tokens_output INTEGER DEFAULT 0,
    duration_ms REAL DEFAULT 0,
    success INTEGER NOT NULL DEFAULT 1,
    cost_usd REAL DEFAULT 0
);

CREATE INDEX IF NOT EXISTS idx_usage_model_time ON usage_records(model_id, timestamp);
```

### Current Ownership Issues

| Problem | Evidence | Impact |
|---------|----------|--------|
| `models.db` opened 4 times | `conductor/mod.rs:64,107,139,172` | Unnecessary connections, potential inconsistency |
| `model_metrics` table written by 2 owners | ModelsDB (CapabilitySource trait) + SqliteMetricsStore (MetricsStore trait) | Race conditions |
| No connection pooling | 4 separate `Mutex<Connection>` objects | Wasted resources |
| `models` table read by ModelsDB, written by ModelsDB | Single owner (correct), but model_metrics is dual-writer | Bug vector |

---

## 8. Frontend (Current)

### Pages

| View | Route | Data Source | Status | Notes |
|------|-------|-------------|--------|-------|
| Chat | `"chat"` | `ChatView.svelte` | Functional | 4 modes: auto, mission, swarm, debate |
| Models | `"models"` | `getHealth()` | Functional | Latency, speed, error rate per model |
| Benchmark | `"benchmark"` | `getCapabilities()` | Functional | Score bars show as text; radar charts expected by users |
| Providers | `"providers"` | `getDashboard()` | Functional | Shows Ollama + "LiteLLM offline" when no keys configured |
| Cost | `"cost"` | `getCostDashboard(since)` | Functional | Today/Yesterday/Week/Month periods |
| Search | `"search"` | `searchSessions()` | Functional | Full-text search across all sessions |
| Build Mode | `"mindmap"` | `scanMindmap()` | Functional but limited | Nodes not clickable; 50 sync iterations on mount |

### State Management (Svelte reactive state)
- `messages` — chat message array
- `steps` — execution step timeline (from workflow events)
- `healthStatus` — 15s polling of `getHealth()` (type mismatch: declared as array but receives object)
- `mode` — current execution mode (auto/mission/swarm/debate)
- `streamStats` — live token count, elapsed time, speed

### API Layer (`api.js`)
~30 thin wrappers around `invoke()` calls. No business logic.

### Known Frontend Limitations

| Issue | Location | Evidence | Severity |
|-------|----------|----------|----------|
| `aggregateProviders()` references `h.provider` | `App.svelte:100` | `ModelHealth` has `model_id`, not `provider` | MEDIUM — wrong data displayed |
| `healthStatus` declared as array | `App.svelte:12` | `getHealth()` returns HashMap/object | LOW — only used in ChatView as prop |
| MindMap nodes not clickable | `MindMapView.svelte:123` | `on:click={() => {}}` empty handler | MEDIUM — Build Mode is read-only |
| Force layout 50 iterations sync | `MindMapView.svelte:49` | Blocks UI for large projects | MEDIUM — performance |
| No radar charts | Benchmark page | CSS bar charts exist, radar charts expected | LOW — cosmetic |

---

## 9. Architecture Gaps

### 9.1 ProviderManager — Duplicated State

**Status: Partially fixed (Stage 1). The `ModelsDB` triple-open was fixed.**

| Aspect | Detail |
|--------|--------|
| **Target** | Single source of truth. No subsystem holds its own provider list. |
| **Current** | Provider list duplicated in 5 places. |
| **Evidence** | `conductor/mod.rs:96` creates `Vec<(String, SharedProvider)>`; `runtime/runtime.rs:24` stores `Vec<(ProviderId, Provider)>`; `health/mod.rs:21` stores `Vec<(String, SharedProvider)>`; `api/mod.rs:30` stores `Vec<(ProviderId, SharedProvider)>`; `knowledge/models.rs:69` receives `&[(String, Provider)]`. |
| **Gap** | HIGH |
| **Priority** | P0 |
| **Files** | `conductor/mod.rs:96-105,143,147`, `runtime/runtime.rs:24,35`, `health/mod.rs:21,27`, `api/mod.rs:30`, `knowledge/models.rs:69` |
| **Risk** | Adding/removing a provider requires syncing all 5 copies. Stale copies cause inconsistent behavior. |

### 9.2 Router — No Real Data

| Aspect | Detail |
|--------|--------|
| **Target** | Router scores models using real latency, cost, health, benchmarks. |
| **Current** | `latency_ms: 0.0` and `cost: 0.0` hardcoded in all explanations. Health data not read. Benchmark data is only seed scores. |
| **Evidence** | `router/explain.rs:18-19`, `router/mod.rs:99-100,151-152` |
| **Gap** | HIGH |
| **Priority** | P0 |
| **Files** | `router/explain.rs`, `router/mod.rs`, `capability_source.rs:88-114` |
| **Risk** | Router cannot optimize for cost or speed. Core differentiator not functional. |

### 9.3 Router Bypasses

| Aspect | Detail |
|--------|--------|
| **Target** | Every LLM call goes through Router. |
| **Current** | 3 places bypass Router: `exec_parallel()`, `resolve_model()` fallback, `resolve_virtual_model()` fallback. |
| **Evidence** | `runtime/runtime.rs:425,939`, `api/openai.rs:75` |
| **Gap** | HIGH |
| **Priority** | P0 |
| **Files** | `runtime/runtime.rs:425,939`, `api/openai.rs:75` |
| **Risk** | Executions in these paths never benefit from intelligent routing. |

### 9.4 Cost Tracking — Placeholder Values

| Aspect | Detail |
|--------|--------|
| **Target** | Every LLM call records real `cost_usd`, `input_tokens`, `output_tokens`. |
| **Current** | `cost_usd: 0.0`, `input_tokens: 0` in NodeResult. `record_usage_detailed()` has zero callers. |
| **Evidence** | `runtime/runtime.rs:322-325`, `metrics/store.rs:73-81` |
| **Gap** | HIGH |
| **Priority** | P0 |
| **Files** | `runtime/runtime.rs:322-325`, `metrics/store.rs:73-81` |
| **Risk** | Cost Dashboard shows $0 for all usage. No cost-based routing possible. |

### 9.5 Health Persistence — Never Writes to SQLite

| Aspect | Detail |
|--------|--------|
| **Target** | HealthMonitor persists per-model health data to SQLite for historical analysis. |
| **Current** | `model_id.contains('/')` check prevents any health data from reaching SQLite because model_id is a bare provider name ("ollama"). |
| **Evidence** | `health/mod.rs:47-64` — `model_id = provider.name` (no '/'), guard at line 61 always false. |
| **Gap** | HIGH |
| **Priority** | P0 |
| **Files** | `health/mod.rs:47-64`, `conductor/mod.rs:143-144` |
| **Risk** | Health data is lost on every restart. Router cannot use historical health. |

### 9.6 ModelsDB — Multiple Opens

| Aspect | Detail |
|--------|--------|
| **Target** | Open database once, reuse handle. |
| **Current** | `ModelsDB::open()` called 3x + `SqliteMetricsStore::open()` = 4 connections to same file. First call result discarded. |
| **Evidence** | `conductor/mod.rs:64` (`let _models_db = ...` unused), `conductor/mod.rs:107`, `conductor/mod.rs:139`, `conductor/mod.rs:172` |
| **Gap** | MEDIUM |
| **Priority** | P1 |
| **Files** | `conductor/mod.rs:64,107,139,172` |
| **Risk** | Resource waste. 4 separate Mutex<Connection> with no coordination. |

### 9.7 Conductor::new() Monolith

| Aspect | Detail |
|--------|--------|
| **Target** | Builder pattern with testable layers. |
| **Current** | Single ~200-line method initializing everything. |
| **Evidence** | `conductor/mod.rs:53-232` |
| **Gap** | MEDIUM |
| **Priority** | P1 |
| **Files** | `conductor/mod.rs` |
| **Risk** | Untestable initialization. Hard to add new providers or storage backends. |

### 9.8 Platform Portability

| Aspect | Detail |
|--------|--------|
| **Target** | Cross-platform: macOS, Windows, Linux, Android. |
| **Current** | `"sh"` hardcoded in ShellRuntime, GitTool. `"rg"` and `"fd"` hardcoded in SearchTool (traits/search.rs was removed; SearchTool in tools/ still uses rg/fd). |
| **Evidence** | `tools/shell.rs`, `tools/git.rs`, `tools/search.rs` |
| **Gap** | MEDIUM |
| **Priority** | P1 |
| **Files** | `tools/shell.rs`, `tools/git.rs`, `tools/search.rs` |
| **Risk** | Crashes on Windows. Requires rg and fd on all platforms. |

### 9.9 Integration Tests

| Aspect | Detail |
|--------|--------|
| **Target** | Tests for all 4 execution modes, Router, UnifiedRuntime, ToolRegistry. |
| **Current** | 6 unit tests in `planner.rs`. Zero integration tests. Zero Router tests. |
| **Evidence** | `planner.rs:351-435` (only tests in entire codebase) |
| **Gap** | MEDIUM |
| **Priority** | P2 |
| **Files** | N/A |
| **Risk** | Regressions not caught. Router changes are untested. |

### 9.10 Frontend Type Safety

| Aspect | Detail |
|--------|--------|
| **Target** | Frontend correctly handles all backend data types. |
| **Current** | `aggregateProviders()` at `App.svelte:100` accesses `h.provider` (doesn't exist on `ModelHealth`). `healthStatus` typed as array but receives map/object. |
| **Evidence** | `App.svelte:12,36,100` |
| **Gap** | MEDIUM |
| **Priority** | P1 |
| **Files** | `App.svelte` |
| **Risk** | Provider detail page shows incorrect/missing data. |

### 9.11 Missing Providers

| Aspect | Detail |
|--------|--------|
| **Target** | Anthropic, Gemini, OpenAI providers. |
| **Current** | ProviderId constants exist but no implementations. |
| **Evidence** | `traits/provider.rs:14-16` |
| **Gap** | LOW (deferred) |
| **Priority** | P2 (after core stabilization) |
| **Files** | N/A |
| **Risk** | Users of those APIs cannot use Conductor. |

---

## 10. Technical Debt

### Critical Bugs (Fixed in Stage 1)

| # | Issue | File | Status |
|---|-------|------|--------|
| B1 | Health data never reaches SQLite | `health/mod.rs:61` | **FIXED** |
| B2 | `exec_parallel()` bypasses Router | `runtime/runtime.rs:425` | **FIXED** |
| B3 | `cost_usd = 0.0` and `input_tokens = 0` in NodeResult | `runtime/runtime.rs:322-325` | **FIXED** (partial) |
| B4 | `record_usage_detailed()` has zero callers | `metrics/store.rs:73-81` | **FIXED** |
| B5 | ModelsDB opened 3x, first result discarded | `conductor/mod.rs:64` | **FIXED** |
| B6 | Frontend references `h.provider` on `ModelHealth` | `App.svelte:100` | **FIXED** |
| B7 | Frontend calls `api.health()` but function is named `getHealth` | `App.svelte:40` | **FIXED** |

### New Subsystems (Stage 5+)

| # | Subsystem | Location | Status |
|---|-----------|----------|--------|
| S1 | PermissionManager | `permission/mod.rs` | **IMPLEMENTED** — centralized permission checking |
| S2 | SqlitePermissionStore | `permission/store.rs` | **IMPLEMENTED** — persistent permission storage |
| S3 | Unified Tool trait (in permission::types) | `permission/types.rs` | **IMPLEMENTED** — `Tool` trait with ToolRequest/ToolResponse |
| S4 | FileSystemTool | `tools/file_system.rs` | **IMPLEMENTED** — 11 operations, registered in ToolRegistry |
| S5 | ShellRuntime | `tools/shell.rs` | **IMPLEMENTED** — cross-platform, registered in ToolRegistry |
| S6 | GitTool | `tools/git.rs` | **IMPLEMENTED** — with GitPermission checks, registered in ToolRegistry |
| S7 | ToolRegistry (updated) | `runtime/context.rs` | **IMPLEMENTED** — unified registry, holds PermissionManager |
| S8 | Conductor integration | `conductor/mod.rs` | **IMPLEMENTED** — ToolRegistry has PermissionManager, all tools go through it |

### What was removed

| # | Removed | Reason |
|---|---------|--------|
| R1 | `tools/developer.rs` (DeveloperRuntime) | Functionality merged into ToolRegistry |
| R2 | `tools/mod.rs` Tool trait (duplicate) | Unified into `permission::types::Tool` |
| R3 | Old `ToolExecutor` trait in `runtime/context.rs` | Replaced by unified `Tool` trait |
| R4 | Old tools in `runtime/tools.rs` (ShellTool, ReadFileTool, etc.) | Replaced by new Tool implementations |

### Current Architecture (Tool System)

```
Conductor
  │
  ├── ToolRegistry (holds PermissionManager)
  │     │
  │     ├── FileSystemTool (via Tool trait)
  │     ├── ShellRuntime (via Tool trait)
  │     ├── GitTool (via Tool trait)
  │     ├── SearchTool (via Tool trait)
  │     └── EchoTool (testing)
  │
  └── PermissionManager
        └── SqlitePermissionStore
```

All tools check permissions via `ToolContext.permission` before executing. No tool can bypass the PermissionManager. Zero bypasses remain (old `conductor/tools.rs` and `traits/search.rs` removed).

### Architectural Debt

| # | Issue | File(s) | Impact |
|---|-------|---------|--------|
| D1 | Provider list duplicated in 5 places | `conductor/mod.rs`, `runtime/runtime.rs`, `health/mod.rs`, `api/mod.rs` | Inconsistent state, sync required |
| D2 | `Conductor::new()` monolithic (~200 lines) | `conductor/mod.rs:53-232` | Untestable, hard to extend |
| D3 | `std::sync::Mutex` in async context | `metrics/store.rs`, `knowledge/models.rs`, `mission.rs`, `session.rs` | Fragile, clippy warns |
| D4 | No trait for storage backends | `mission.rs` vs `session.rs` | Duplicated CRUD code |
| D5 | `SessionManager.create_session()` / `create_session_async()` duplicates | `session.rs:181-199` | Dead code |
| D6 | `DashboardSnapshot.model_count = 0` hardcoded | `provider_manager.rs:87` | Missing data from ModelsDB |
| D7 | `edition = "2024"` in Cargo.toml | `orchestrator/Cargo.toml:4` | Requires nightly Rust on some targets |
| D8 | `resolve_data_dir()` fragile fallback | `conductor/mod.rs:291-312` | May create `./knowledge/` in unexpected locations |

### Platform Issues

| # | Issue | File | Line | Impact |
|---|-------|------|------|--------|
| P1 | `"sh"` hardcoded in ShellRuntime | `tools/shell.rs` | — | Windows crash |
| P2 | `"sh"` hardcoded in GitTool | `tools/git.rs` | — | Windows crash |
| P3 | `"rg"` (ripgrep) hardcoded in SearchTool | `tools/search.rs` | — | Requires external binary |
| P4 | `"fd"` (fd-find) hardcoded in SearchTool | `tools/search.rs` | — | Requires external binary |

### Performance Issues

| # | Issue | File | Line | Impact |
|---|-------|------|------|--------|
| F1 | MindMap force layout 50 iterations sync | `MindMapView.svelte` | 49 | UI block on large projects |
| F2 | Health check runs sequentially | `health/mod.rs` | 47 | Slow for many providers |
| F3 | No capability cache — reads SQLite on every route | `knowledge/models.rs` | 439-513 | Database query per routing decision |

### Agent Loop Issues

| # | Issue | File | Impact |
|---|-------|------|--------|
| A1 | `run_stream_chat()` calls `cond.chat()` (no tools) instead of `cond.chat_with_tools()` | `conductor-tauri/src-tauri/src/app.rs` | Agent says "I don't have physical access" — tools never invoked |
| A2 | Tool names in `chat_with_tools()` hardcoded as `read_file`/`write_file`/`glob`/`search`/`bash` | `conductor/conductor/mod.rs` | Names don't match registered tools (`fs`, `search`, `shell`, `git`); LLM calls wrong names |
| A3 | Tool prompt is a hardcoded string, not auto-generated from ToolRegistry descriptors | `conductor/mod.rs` | Stale when tools change; no tool metadata exposed |
| A4 | `formatSteps()` appends `Execution steps` `<details>` block to assistant message content | `ChatView.svelte:223-224` | Duplicates `StepTimeline` UI; pollutes message history sent to LLM |
| A5 | `ModelFallback` emits raw token string `"\n\n\u{21bb} {} → {}: {}\n\n"` instead of structured event | `conductor-tauri/src-tauri/src/app.rs` | Frontend can't distinguish fallback from model output; token stream polluted |
| A6 | `\u2026` in Svelte HTML attributes renders literally as `\u2026` instead of `…` | `ChatView.svelte:427`, `App.svelte:184,229,308,314` | Visible unicode escape in UI |
| A7 | Desktop layout left-aligned, not centered; not optimized for large screens | `App.svelte` CSS | Poor desktop UX |
| A8 | APK unsigned — cannot be installed on Android 16 (Nothing Phone 2) | `conductor-tauri/src-tauri/gen/android/` | No usable Android build |
| A9 | No primary icon source — `src-tauri/icons/icon.png` does not exist | `conductor-tauri/src-tauri/icons/` | `cargo tauri icon` fails; macOS `.icns` exists at old path |

### Maintainability Issues

| # | Issue | Evidence | Impact |
|---|-------|----------|--------|
| M1 | 6 test cases total, all in one file | `planner.rs:351-435` | No regression protection |
| M2 | `cargo clippy` has 2 warnings | `await_holding_lock`, `module_inception` | Code quality |
| M3 | No Rustdoc comments on public API | All files | Hard to understand module contracts |
| M4 | `BETA_CHECKLIST.md` has duplicate sections | Lines 91+ repeat lines 13-28 | Documentation maintenance |

---

## 11. TODO Roadmap

### Stage 1 — Fix Runtime Core (P0) ✅ COMPLETED

| # | Task | Reason | Dependencies | Files | Complexity | Impact | Status |
|---|------|--------|-------------|-------|------------|--------|--------|
| 1.1 | Fix `exec_parallel()` to use Router | Bypass makes parallel mode un-routed | None | `runtime/runtime.rs:402-484` | Small | All parallel executions use correct model | ✅ COMPLETED |
| 1.2 | Remove duplicate `ModelsDB::open()` calls | Resource waste, inconsistency risk | None | `conductor/mod.rs:64` | Small | Single connection, consistent state | ✅ COMPLETED |
| 1.3 | Fix HealthMonitor persistence | Health data currently lost | None | `health/mod.rs:61-63` | Small | Health reaches SQLite | ✅ COMPLETED |
| 1.4 | Propagate real tokens and cost through NodeResult | No cost tracking without this | None | `runtime/runtime.rs:305-338` | Small | Cost Dashboard works | ✅ COMPLETED |
| 1.5 | Fix `aggregateProviders()` in App.svelte | Incorrect field reference | None | `App.svelte:100` | Small | Provider health page works | ✅ COMPLETED |
| 1.6 | Fix `api.health()` → `api.getHealth()` in App.svelte | Non-existent function call | None | `App.svelte:40` | Small | Health polling works | ✅ COMPLETED |
| 1.7 | Call `record_usage_detailed()` from Runtime | Method exists but unused | 1.4 | `runtime/runtime.rs:670-681` | Small | Full metric fidelity | ✅ COMPLETED |

### Stage 2 — Router 2.0 (P0/P1)

| # | Task | Reason | Dependencies | Files | Complexity | Impact | Status |
|---|------|--------|-------------|-------|------------|--------|--------|
| 2.1 | Integrate real latency data into Router scoring | Router needs real data | Stage 1.3 (health persistence) | `router/mod.rs`, `router/explain.rs`, `capability_source.rs` | Medium | Routing considers actual speed | PENDING |
| 2.2 | Integrate real cost data into Router scoring | Price-awareness is core differentiator | Stage 1.4 (cost propagation) | `router/mod.rs`, `runtime/runtime.rs` | Medium | Routing considers actual cost | PENDING |
| 2.3 | Add weighted scoring with configurable weights | Required for flexible routing | 2.1, 2.2 | `router/mod.rs`, `policy.rs` | Medium | Users can tune routing | PENDING |
| 2.4 | Add factor breakdown to RoutingExplanation | Explainability is key for user trust | 2.3 | `router/explain.rs` | Small | Users see WHY a model was chosen | PENDING |
| 2.5 | Call `record_usage_detailed()` from Runtime | Method exists but unused | Stage 1.4 | `runtime/runtime.rs:884-890` | Small | Full metric fidelity | PENDING |

### Stage 3 — ProviderManager as True Singleton (P1)

| # | Task | Reason | Dependencies | Files | Complexity | Impact | Status |
|---|------|--------|-------------|-------|------------|--------|--------|
| 3.1 | Remove provider Vec from UnifiedRuntime | Duplicate list creates inconsistency risk | Stage 1 (core stable) | `runtime/runtime.rs:24,35` | Medium | Runtime goes through ProviderManager | PENDING |
| 3.2 | Remove provider Vec from HealthMonitor | Duplicate list | Stage 1 | `health/mod.rs:21,27` | Medium | HealthMonitor goes through ProviderManager | PENDING |
| 3.3 | Remove provider Vec from AppState | Duplicate list | Stage 1 | `api/mod.rs:30` | Medium | API goes through ProviderManager | PENDING |
| 3.4 | Remove raw Vec from Conductor::new() | Last raw Vec | Stage 1, 3.1-3.3 | `conductor/mod.rs:96-105,143,147` | Medium | No raw provider lists anywhere | PENDING |

### Stage 4 — Builder Pattern for Conductor (P1/P2)

| # | Task | Reason | Dependencies | Files | Complexity | Impact | Status |
|---|------|--------|-------------|-------|------------|--------|--------|
| 4.1 | Extract DataLayer builder | Testable DB setup | Stage 1.2 (single DB open) | `conductor/mod.rs` | Medium | Testable initialization | PENDING |
| 4.2 | Extract ProviderBuilder | Testable provider setup | Stage 3 (ProviderManager as source of truth) | `conductor/mod.rs` | Medium | Testable provider creation | PENDING |
| 4.3 | Extract RuntimeBuilder | Testable runtime setup | 4.2 | `conductor/mod.rs` | Medium | Testable runtime creation | PENDING |
| 4.4 | Extract RouterBuilder | Testable router setup | 2.1-2.4 | `conductor/mod.rs` | Medium | Testable router creation | PENDING |

### Stage 5 — Integration Tests (P2)

| # | Task | Reason | Dependencies | Files | Complexity | Impact | Status |
|---|------|--------|-------------|-------|------------|--------|--------|
| 5.1 | Router integration tests | Router changes need safety net | Stage 2 (Router 2.0 complete) | `tests/` | Medium | Regression prevention | PENDING |
| 5.2 | Runtime integration tests | Execution pipeline changes need safety net | Stage 1 (core stable) | `tests/` | Medium | Regression prevention | PENDING |
| 5.3 | ProviderManager tests | Provider registration changes | Stage 3 | `tests/` | Small | Regression prevention | PENDING |

### Phase 6A — Tool Architecture Consolidation (P0) ✅ COMPLETED

| # | Task | Reason | Files | Status |
|---|------|--------|-------|--------|
| 6A.1 | Unified Tool trait in permission::types | Single interface for all tools | `permission/types.rs` | ✅ |
| 6A.2 | PermissionManager + PermissionConfig | Centralized permission checking | `permission/mod.rs` | ✅ |
| 6A.3 | SqlitePermissionStore | Persistent permission storage | `permission/store.rs` | ✅ |
| 6A.4 | FileSystemTool (11 operations) | Filesystem through PermissionManager | `tools/file_system.rs` | ✅ |
| 6A.5 | ShellRuntime (cross-platform) | Shell execution with permission checks | `tools/shell.rs` | ✅ |
| 6A.6 | GitTool with permission checks | Git through PermissionManager | `tools/git.rs` | ✅ |
| 6A.7 | SearchTool (replaces traits/search.rs) | Search through PermissionManager | `tools/search.rs` | ✅ |
| 6A.8 | Remove conductor/tools.rs (old bypass) | Eliminate direct tool access | `conductor/tools.rs` removed | ✅ |
| 6A.9 | Remove traits/search.rs (old bypass) | Eliminate direct search backend | `traits/search.rs` removed | ✅ |
| 6A.10 | PermissionManager stores (RwLock config) | Interior mutability for permission state | `permission/mod.rs` | ✅ |
| 6A.11 | Tauri IPC routes all tools through execute_tool() | No frontend bypass | `app.rs` | ✅ |
| 6A.12 | ADR-012 (Unified Tool Registry) | Architectural decision record | `docs/adr/012-unified-tool-registry.md` | ✅ |
| 6A.13 | ADR-013 (Centralized Permission Manager) | Architectural decision record | `docs/adr/013-centralized-permission-manager.md` | ✅ |

### Phase 6B — Agent Loop Fix & UI Polish (P0)

| # | Task | Reason | Dependencies | Files | Complexity | Status |
|---|------|--------|-------------|-------|------------|--------|
| 6B.1 | ToolDescriptor + ToolCategory + PermissionKind + ParameterDescriptor | Structured metadata for all tools | 6A.1 | `permission/types.rs` | 2h | PENDING |
| 6B.2 | Tool::descriptor() on all 5 tools (FileSystem, Search, Shell, Git, Echo) | Each tool publishes its metadata | 6B.1 | `tools/*.rs` | 2h | PENDING |
| 6B.3 | ToolRegistry::descriptors() + build_prompt() + validate() | Auto-generated tool prompt + integrity check | 6B.2 | `runtime/context.rs` | 2h | PENDING |
| 6B.4 | Wire chat_with_tools() into streaming path | `run_stream_chat()` calls `cond.chat_with_tools()` with auto-generated prompt | 6B.3 | `app.rs`, `conductor/chat.rs` | 1h | PENDING |
| 6B.5 | Fix hardcoded tool names in chat_with_tools | Names must match registered tools (fs, search, shell, git) | 6B.4 | `conductor/chat.rs` or `conductor/mod.rs` | 0.5h | PENDING |
| 6B.6 | ToolExecutionResult struct + [TOOL_RESULT] formatter | Structured tool result for LLM comprehension | 6B.1 | `permission/types.rs` | 1h | PENDING |
| 6B.7 | Format tool results into chat message stream | LLM sees tool output in conversation | 6B.6 | `conductor/chat.rs` | 1h | PENDING |
| 6B.8 | Integration test: read_file → search → git_status | Full tool call chain through streaming | 6B.4-6B.7 | `tests/` | 2h | PENDING |
| 6B.9 | `\u2026` → actual `…` in all Svelte files | Unicode escape renders literally in HTML | None | `ChatView.svelte`, `App.svelte` | 0.5h | PENDING |
| 6B.10 | Desktop layout CSS fix (centered, max-width) | Left-aligned layout not optimized for desktop | None | `App.svelte` CSS | 0.5h | PENDING |
| 6B.11 | Remove formatSteps() from assistant message | Duplicates StepTimeline UI; pollutes LLM context | None | `ChatView.svelte` | 0.5h | PENDING |
| 6B.12 | ModelFallback → RuntimeEvent (not raw tokens) | Structured event, not token string | None | `app.rs`, `events.rs` | 1h | PENDING |
| 6B.13 | Debug APK sign + icons via `cargo tauri icon` | Installable Android build | None | `src-tauri/icons/`, Gradle config | 1h | PENDING |
| 6B.14 | TEST_SCENARIOS.md | Manual test documentation | 6B.8 | `docs/TEST_SCENARIOS.md` | 1h | PENDING |

### Stage 7 — Frontend Permission Dialog (P1)

| # | Task | Reason | Dependencies | Files | Complexity | Impact | Status |
|---|------|--------|-------------|-------|------------|--------|--------|
| 7.1 | Permission dialog on startup | User-facing permission request | Phase 6A | New: `SettingsDialog.svelte`, `app.rs` | Medium | UX | PENDING |
| 7.2 | Permission settings page | Modify permissions after startup | Phase 6A | New: `SettingsPage.svelte`, `App.svelte` | Medium | UX | PENDING |
| 7.3 | Tauri IPC for developer tools | Frontend access to ToolRegistry | Phase 6A | `app.rs`, `api.js` | Small | Integration | PENDING |

### Stage 8 — Autonomous Agent Loop (P2)

| # | Task | Reason | Dependencies | Files | Complexity | Impact | Status |
|---|------|--------|-------------|-------|------------|--------|--------|
| 8.1 | AutonomousAgent module | Self-directed task execution | Stage 6, 7 | New: `autonomous/mod.rs` | Large | Core feature | PENDING |
| 8.2 | Tool-based planning loop | Decompose task → execute tools → verify | 8.1 | `autonomous/mod.rs` | Large | Core feature | PENDING |
| 8.3 | Self-verification step | Run builds/tests between edits | 8.1 | `autonomous/mod.rs` | Medium | Quality | PENDING |