# Architecture Decision Records — Conductor

> **Purpose**: Document important architectural decisions, their context, and consequences.
> **Status**: Active — new ADRs are added as decisions are made.

---

## ADR-001: Unified Runtime

**Status**: ACCEPTED AND IMPLEMENTED

**Context**: The platform supports multiple execution modes: simple chat, tool-augmented chat (agent), workflow DAGs, swarm (parallel), round table (debate), and missions (persistent workflows). Earlier versions had separate runtimes for each mode, leading to duplicated retry logic, inconsistent streaming, and untested code paths.

**Problem**: How to avoid code duplication across 6+ execution modes while supporting divergent behaviors (streaming vs batch, single-node vs DAG, local vs persisted)?

**Decision**: A single `UnifiedRuntime` struct that is mode-agnostic. All modes express their intent as a `Workflow` (a DAG of nodes). The Runtime executes nodes in dependency order, handling LLM calls, tool calls, conditionals, parallel branches, budget enforcement, retries, fallbacks, and event publishing uniformly.

```
Workflow.chat() → single LLM node
Workflow.plan() → multi-node DAG
MissionRuntime → wraps UnifiedRuntime + SQLite persistence
Swarm → parallel subtasks via UnifiedRuntime.exec_llm()
RoundTable → sequential discussions via UnifiedRuntime.exec_llm()
```

**Alternatives Considered**:
- Separate runtimes per mode — rejected due to code duplication
- Trait-based runtime with mode-specific implementations — rejected as premature abstraction
- One runtime per provider — rejected as over-engineering

**Consequences**:
- Positive: Single code path for retries, fallbacks, streaming, budget, metrics
- Positive: Adding a new mode requires only constructing the right Workflow
- Negative: Workflow abstraction adds indirection for simple chat
- Negative: Runtime constructor accepts a provider Vec instead of going through ProviderManager (ADR-002 violation, see Gap 9.1 in PROJECT_STATE.md)

**Affected Modules**: `runtime/runtime.rs`, `runtime/types.rs`, `runtime/context.rs`

---

## ADR-002: ProviderManager as Single Source of Truth

**Status**: ACCEPTED BUT NOT FULLY IMPLEMENTED

**Context**: Providers were originally stored as `Vec<(String, Arc<dyn Provider>)>` and passed around to every subsystem that needed them. This made it impossible to add or remove providers at runtime, and any change required updating every copy.

**Problem**: How to eliminate duplicated provider lists and enable future hot-reload?

**Decision**: Create `ProviderManager` as a thin facade over `IndexMap<ProviderId, Arc<dyn Provider>>`. All provider access must go through this struct. No subsystem holds its own copy.

**Alternatives Considered**:
- Global singleton — rejected for testability reasons
- Arc<RwLock<HashMap>> passed everywhere — rejected; too many permission concerns
- Actor pattern with message passing — rejected as over-engineered for current needs

**Consequences**:
- Positive: Centralized registration, unified snapshot(), clear API
- Positive: `DashboardSnapshot` DTO prevents API signature growth
- Positive: Testable — mock ProviderManager in unit tests
- **NEGATIVE (GAP)**: Current code still duplicates provider lists in 5 places. The `Vec<(String, SharedProvider)>` in `Conductor::new()` (line 96) is cloned into `UnifiedRuntime` (line 147), `HealthMonitor` (line 143), `ModelsDB.sync_from_providers()` (line 113), and rebuilt in `AppState` (main.rs:23-28). Only `Conductor.list_models()` and `Conductor.dashboard()` actually use ProviderManager.

**Affected Modules**: `provider_manager.rs`, `conductor/mod.rs`, `runtime/runtime.rs`, `health/mod.rs`, `api/mod.rs`

**Current Implementation Status**: 30% — ProviderManager struct exists and is used for `list()` and `snapshot()`, but the legacy Vec copy is still the primary provider carrier.

---

## ADR-003: Router-Based Model Selection

**Status**: ACCEPTED AND PARTIALLY IMPLEMENTED

**Context**: Without a centralized model selection strategy, each execution mode would independently decide which model to use, leading to inconsistent behavior and no way to optimize for cost, speed, or capability.

**Problem**: How to ensure every LLM call goes through the same selection algorithm?

**Decision**: Introduce a `Router` that receives a task description and returns a ranked list of models with scores. All execution modes must go through the Router for model selection, never choosing a provider directly.

```rust
pub async fn route(&self, task: &str) -> RoutingDecision;
pub async fn route_with_profile(&self, profile: &Profile, providers: &[ProviderId]) -> ProfileRoutingResult;
```

**Alternatives Considered**:
- LLM-based routing (ask the model itself) — rejected for cost and latency
- Round-robin — rejected for lack of intelligence
- Hardcoded model per profile — rejected as inflexible

**Consequences**:
- Positive: Centralized scoring, filtering, and explainability
- Positive: Can add benchmark data, health data, and cost data later
- **NEGATIVE (GAP)**: Router currently lacks real data — `latency_ms: 0.0`, `cost: 0.0` hardcoded
- **NEGATIVE (GAP)**: 3 code paths bypass the Router entirely
- Negative: Task classification is keyword-based, not LLM-based — misses nuanced requirements

**Affected Modules**: `router/mod.rs`, `router/explain.rs`, `conductor/routing.rs`

---

## ADR-004: EventBus for Streaming and Decoupling

**Status**: ACCEPTED AND IMPLEMENTED

**Context**: Streaming LLM responses to the frontend, logging execution steps, and monitoring all require a standardized event mechanism. Direct function calls between subsystems would create tight coupling.

**Problem**: How to decouple subsystems while supporting streaming, logging, and real-time UI updates?

**Decision**: Use `tokio::sync::broadcast` channel as a central EventBus. `WorkflowEvent` is a tagged enum with 14 variants covering the full execution lifecycle.

```rust
pub struct EventBus {
    tx: broadcast::Sender<WorkflowEvent>,
}

impl EventBus {
    pub fn publish(&self, event: WorkflowEvent);  // Publisher (Runtime, Router, etc.)
    pub fn subscribe(&self) -> Receiver<WorkflowEvent>;  // Consumer (Tauri emit, logging, metrics)
}
```

**Alternatives Considered**:
- `tokio::sync::mpsc` per consumer — rejected for fan-out complexity
- Callback-based — rejected as non-async-friendly
- Actor framework (actix) — rejected for weight

**Consequences**:
- Positive: Decoupled streaming — Runtime publishes, Frontend consumes via Tauri emit
- Positive: Easy to add new consumers (logging, metrics, observability)
- Positive: Channel capacity of 4096 absorbs burst traffic
- Negative: If channel is full, events are dropped with a warning (`tracing::warn`)
- Negative: No backpressure — all subscribers must keep up or miss events

**Affected Modules**: `events.rs`, `runtime/context.rs`, `runtime/runtime.rs`, `conductor/chat.rs`

---

## ADR-005: Workflow DAG as Universal Execution Unit

**Status**: ACCEPTED AND IMPLEMENTED

**Context**: Different execution modes (chat, swarm, mission, debate) have different needs: single LLM call, tool-augmented agent, parallel subtasks, persistent workflows. Rather than building separate abstractions, there should be a single representation that all modes can target.

**Problem**: How to represent all execution modes uniformly?

**Decision**: A `Workflow` is a DAG of `Node` elements. Each Node has a `NodeKind` (LLM, Tool, Conditional, Parallel, AskUser, Finish). The UnifiedRuntime executes the DAG in topological order.

```rust
pub struct Workflow {
    pub id: String,
    pub nodes: Vec<Node>,
    pub entry_point: String,
}

pub enum NodeKind {
    LLM(LLMConfig),
    Tool(ToolConfig),
    AskUser(AskUserConfig),
    Parallel(ParallelConfig),
    Condition { variable, then_id, else_id },
    Finish { output },
}
```

**Alternatives Considered**:
- Separate function per mode — rejected for code duplication
- Trait-based execution — rejected as over-engineered
- State machine per mode — rejected for complexity

**Consequences**:
- Positive: Single execution loop (`execute()`) handles all modes
- Positive: Easy to add new node kinds
- Negative: Simple chat requires constructing a 1-node Workflow (indirection)
- Negative: Conditional nodes require understanding the DAG structure

**Affected Modules**: `runtime/types.rs`, `runtime/runtime.rs`

---

## ADR-006: MetricsStore Trait for Testable Persistence

**Status**: ACCEPTED AND PARTIALLY IMPLEMENTED

**Context**: Usage recording, health tracking, and cost analytics all need persistent storage. SQLite was chosen for embedding. The implementation should be swappable for testing.

**Problem**: How to persist metrics without coupling to SQLite?

**Decision**: Define a `MetricsStore` async trait with methods for recording usage, updating health, and querying aggregations. `SqliteMetricsStore` is the production implementation. Tests can use a mock.

```rust
#[async_trait]
pub trait MetricsStore: Send + Sync {
    async fn record_usage(...) -> anyhow::Result<()>;
    async fn record_usage_detailed(...) -> anyhow::Result<()>;
    async fn get_usage_summary_total(...) -> anyhow::Result<CostDashboard>;
    // ... 9 more methods
}
```

**Alternatives Considered**:
- Direct SQLite calls everywhere — rejected for testability
- Repository pattern with full abstraction — rejected as over-engineered
- In-memory store for development — rejected (SQLite bundled)

**Consequences**:
- Positive: Testable — can mock MetricsStore in Runtime tests
- Positive: `CostDashboard` is a single DTO for all dashboard queries
- **NEGATIVE (GAP)**: `record_usage_detailed()` has zero callers — the detailed method exists in the trait but is never invoked
- **NEGATIVE**: Trait has 12 methods — large surface area
- **NEGATIVE**: Uses `std::sync::Mutex<Connection>` in async context (clippy warns)

**Affected Modules**: `metrics/store.rs`, `metrics/mod.rs`, `runtime/runtime.rs`, `health/mod.rs`

---

## ADR-007: Streaming Through Provider → EventBus → Tauri

**Status**: ACCEPTED AND IMPLEMENTED

**Context**: LLM responses can take 10-60 seconds. Users expect streaming updates. The frontend runs in a WebView and communicates with Rust via Tauri IPC.

**Problem**: How to stream LLM tokens from provider to frontend?

**Decision**: Each provider implements `call_stream()` returning a `Pin<Box<dyn Stream<Item = ModelStreamEvent> + Send>>`. The Runtime iterates this stream, publishing each token as a `WorkflowEvent::LlmToken` on the EventBus. The Tauri layer subscribes to the EventBus and emits events to the frontend via `app_handle.emit()`.

```
Provider.call_stream()
  → async_stream yields ModelStreamEvent { delta, done, tokens, error }
  → UnifiedRuntime.exec_llm_stream_inner()
    → EventBus.publish(LlmToken { delta })
    → EventBus.publish(LlmStepFinished { ... })
  → Tauri event listener
    → app_handle.emit("stream-token", ...)
    → app_handle.emit("stream-done", ...)
  → Frontend ChatView.svelte
    → listen("stream-token", e => appendToMessage(e.payload.delta))
```

**Alternatives Considered**:
- WebSocket from axum server — rejected for Tauri desktop use case
- Direct Tauri emit from provider — rejected (bypasses EventBus)
- Polling — rejected for latency

**Consequences**:
- Positive: Standardized streaming across all providers
- Positive: Fallback and routing events also stream to frontend
- Positive: Abort works by checking `AtomicBool` between tokens
- Negative: Two streams exist concurrently during streaming (Provider stream + Tauri emit) — must coordinate shutdown

**Affected Modules**: `runtime/runtime.rs`, `events.rs`, `conductor-tauri/src/app.rs`, `ChatView.svelte`

---

## ADR-008: SQLite Persistence via Bundled rusqlite

**Status**: ACCEPTED AND IMPLEMENTED

**Context**: The platform needs persistent storage for model registry, usage records, health data, chat sessions, and mission workflows. SQLite is the natural choice because it requires no server, supports concurrent reads, and works cross-platform.

**Decision**: Use `rusqlite` with the `bundled` feature (compiles SQLite from source). Separate databases for separate concerns: `models.db` (models + metrics + usage), `missions.db` (missions), `sessions.db` (sessions).

**Alternatives Considered**:
- SQLite via C library (`libsqlite3-sys`) — rejected for portability
- PostgreSQL / MySQL — rejected for desktop use case
- sled / lmdb — rejected for lack of SQL querying
- Single database — partially rejected; currently 3 databases, should be merged

**Consequences**:
- Positive: No external database setup
- Positive: Bundled SQLite works on all platforms including Android
- Positive: `rusqlite` is well-maintained and async-friendly via `spawn_blocking`
- Negative: 3 separate databases with separate Mutex locks (should be 1)
- Negative: `std::sync::Mutex<Connection>` in async context (clippy warning `await_holding_lock`)
- Negative: Currently 4 connections to models.db from different subsystems

**Affected Modules**: `knowledge/models.rs`, `metrics/store.rs`, `mission.rs`, `session.rs`

---

## ADR-009: CapabilitySource as Model Registry Interface

**Status**: ACCEPTED AND PARTIALLY IMPLEMENTED

**Context**: The Router needs access to model capabilities (scores, features, prices) to make routing decisions. The initial implementation uses SQLite, but future implementations might use in-memory caches or remote registries.

**Problem**: How to decouple the Router from the model registry storage?

**Decision**: Define a `CapabilitySource` trait that abstracts model capability data. `ModelsDB` implements this trait. The Router only depends on `Box<dyn CapabilitySource>`.

```rust
#[async_trait]
pub trait CapabilitySource: Send + Sync {
    async fn get_models(&self) -> Vec<ModelCapability>;
    async fn get_model(&self, id: &str) -> Option<ModelCapability>;
    async fn score_models(&self, task: &TaskProfile) -> Vec<(String, f64)>;
    async fn model_capabilities(&self, model_id: &str) -> HashMap<String, f64>;
    // ...
}
```

**Alternatives Considered**:
- Direct SQLite access from Router — rejected for testability
- Static JSON file — rejected for dynamism
- Remote API — rejected for offline resilience

**Consequences**:
- Positive: Router is storage-agnostic
- Positive: Can add caching layer later (ADR-010)
- Negative: `score_models()` has a default implementation in the trait — violates separation of concerns
- Negative: `model_capabilities()` returns `HashMap<String, f64>` — type-unsafe

**Affected Modules**: `traits/capability_source.rs`, `knowledge/models.rs`, `router/mod.rs`

---

## ADR-010: Profile-Based Routing Policies

**Status**: ACCEPTED AND IMPLEMENTED

**Context**: Users need different routing behaviors depending on their task: fast responses for chat, high quality for research, low cost for batch processing, local-only for privacy.

**Problem**: How to encode user routing preferences without requiring code changes?

**Decision**: Named `Profile` structs with capability weights and constraints. 12 profiles are defined: auto, fast, balanced, quality, local, cheap, coding, architect, swarm, debate, research, vision, offline.

```rust
pub struct Profile {
    pub name: String,
    pub prefer_local: bool,
    pub max_cost_per_request: Option<f64>,
    pub max_latency_ms: Option<f64>,
    pub offline_fallback: Option<String>,
    pub allow_cloud: bool,
    pub capability_weights: HashMap<String, f64>,
}
```

**Alternatives Considered**:
- User-defined scripts — rejected for security
- TOML/JSON config files — future possibility
- LLM-generated profiles — rejected for predictability

**Consequences**:
- Positive: Clear mapping from user intent to routing behavior
- Positive: Extensible — new profiles added as const functions
- Negative: Profile constraints (max_cost, max_latency) are NOT enforced by the Router — they only affect capability weights
- Negative: `offline_fallback` is a string, not a structured reference

**Affected Modules**: `policy.rs`, `router/mod.rs`, `router/explain.rs`

---

## ADR-011: Tauri v2 for Desktop + Mobile

**Status**: ACCEPTED AND IMPLEMENTED

**Context**: The platform needs a cross-platform GUI that works on macOS, Windows, Linux, and ideally Android/iOS. Web-based UI with native backend provides the best developer experience and code reuse.

**Decision**: Tauri v2 with Svelte 5 frontend. Native Rust backend communicates with Svelte via IPC (invoke + event emit). `tauri::mobile_entry_point` for Android support.

**Alternatives Considered**:
- Electron — rejected for bundle size and memory usage
- React Native — rejected for Rust integration complexity
- Flutter — rejected for Rust FFI complexity

**Consequences**:
- Positive: Small binary (~5MB vs Electron's ~150MB)
- Positive: Svelte 5 provides reactive UI with minimal boilerplate
- Positive: Android APK built and working (debug mode)
- Negative: reqwest must use rustls-tls (not native-tls) for Android compatibility
- Negative: Java 26 incompatible with Gradle 8.14 — requires Java 17 for Android builds
- Negative: No system image for Android emulator testing

**Affected Modules**: `conductor-tauri/`, `conductor-tauri/src-tauri/`

---

## ADR-012: ProviderId as Typed Identifier

**Status**: ACCEPTED AND IMPLEMENTED

**Context**: Provider names were originally passed as `String`, leading to typos, case sensitivity issues, and no compile-time checking. Every subsystem did its own string matching.

**Problem**: How to make provider identification type-safe and efficient?

**Decision**: Create `ProviderId(Cow<'static, str>)` with const constructor variants for known providers.

```rust
pub struct ProviderId(Cow<'static, str>);

impl ProviderId {
    pub const OLLAMA: ProviderId = ProviderId(Cow::Borrowed("ollama"));
    pub const LITELLM: ProviderId = ProviderId(Cow::Borrowed("litellm"));
    pub const GROQ: ProviderId = ProviderId(Cow::Borrowed("groq"));
    pub const OPENROUTER: ProviderId = ProviderId(Cow::Borrowed("openrouter"));
    pub const ANTHROPIC: ProviderId = ProviderId(Cow::Borrowed("anthropic"));
    pub const GEMINI: ProviderId = ProviderId(Cow::Borrowed("gemini"));
    pub const OPENAI: ProviderId = ProviderId(Cow::Borrowed("openai"));
}
```

**Alternatives Considered**:
- Enum — rejected because it would require recompilation to add providers
- String newtype without const — accepted but less ergonomic
- `&'static str` — rejected for flexibility (dynamic providers)

**Consequences**:
- Positive: Compile-time safety for known providers
- Positive: `Cow` avoids allocation for const variants
- Positive: `From<&str>` and `Display` implemented for ergonomics
- Negative: Dynamic providers (via `ProviderId::new("...")`) allocate

**Affected Modules**: `traits/provider.rs`, `provider_manager.rs`, `conductor/mod.rs`, `runtime/runtime.rs`, `api/mod.rs`

---

## ADR-013: Knowledge Subsystem Split

**Status**: ACCEPTED AND IMPLEMENTED (BASIC FORM)

**Context**: The platform needs a model registry with capabilities, pricing, and runtime metrics. Storage should be separate from the routing logic.

**Decision**: Create `knowledge/` subsystem with `ModelsDB` as the model registry. The `CapabilitySource` trait bridges ModelsDB to the Router. Separate `mission.rs` and `session.rs` handle their own persistence.

**Alternatives Considered**:
- Single `knowledge_base` module — rejected; would combine too many concerns
- External service — rejected for desktop use case
- No registry — rejected; Router would have no data

**Consequences**:
- Positive: Clear separation: ModelsDB owns model data, Router queries via trait
- Positive: Seeded default model data works offline
- Negative: 3 separate databases (models.db, missions.db, sessions.db)
- Negative: ModelsDB is both a CapabilitySource AND a metrics writer — dual role

**Affected Modules**: `knowledge/models.rs`, `traits/capability_source.rs`, `mission.rs`, `session.rs`

---

## ADR-014: Cancel via Shared AtomicBool

**Status**: SUPERSEDED BY [ADR-017](adr/017-cancellation-token.md)

**Context**: Streaming LLM calls can take a long time. Users need to cancel mid-generation without restarting the application.

**Problem**: How to safely abort an in-progress LLM call from a Tauri command?

**Decision**: A shared `Arc<AtomicBool>` flag that is checked between tokens during streaming. The flag is set by the `abort_stream()` Tauri command.

**Alternatives Considered**:
- `tokio::sync::CancellationToken` — rejected for simplicity (AtomicBool is sufficient)
- Dropping the stream receiver — rejected; provider would continue running
- Channel-based cancellation — rejected as over-engineered

**Consequences**:
- Positive: Simple, lightweight, no dependencies
- Positive: Checked every 200ms (via `tokio::select!` timeout)
- Positive: Works with any provider — no protocol changes needed
- Negative: Cannot cancel mid-token — only between tokens
- Negative: If provider doesn't respect HTTP connection close, resources may leak

**Affected Modules**: `runtime/runtime.rs`, `conductor/mod.rs`, `conductor-tauri/src/app.rs`

---

## ADR-015: Standalone HTTP API (axum) + Tauri IPC

**Status**: ACCEPTED AND IMPLEMENTED

**Context**: The platform needs both a desktop GUI (Tauri) and a programmatic API (for scripts, CI/CD, and integration).

**Decision**: Provide both interfaces from the same Rust crate:
1. `conductor-core` library — contains all business logic
2. `conductor-server` binary — standalone axum HTTP server
3. `conductor-tauri` binary — Tauri desktop app, uses conductor-core

**Alternatives Considered**:
- Tauri-only — rejected for API access
- Axum-only — rejected for desktop UX
- Embedded HTTP in Tauri — rejected for complexity

**Consequences**:
- Positive: Same code, two interfaces
- Positive: OpenAI-compatible API (`/v1/chat/completions`) for tool compatibility
- Positive: Tauri IPC and HTTP API share the same UnifiedRuntime
- Negative: `AppState` in `api/mod.rs` duplicates the provider list (ADR-002 violation)
- Negative: HTTP server has no authentication or rate limiting

**Affected Modules**: `api/mod.rs` (axum), `api/openai.rs` (OpenAI-compat), `main.rs` (standalone server)

---

## ADR-016: Unified Workflow Framework

**Status**: ACCEPTED AND IMPLEMENTED

**Context**: Conductor had separate entry points for each execution mode. Adding a new mode required duplicating event publishing, abort handling, and streaming code.

**Decision**: Single entry point `Conductor.execute(WorkflowConfig)` dispatches to mode implementations. All modes get automatic `WorkflowStarted` / `WorkflowCompleted` events, shared `CancellationToken`, and `EventBus` streaming.

See [adr/016-workflow-framework.md](adr/016-workflow-framework.md) for full details.

---

## ADR-017: Unified CancellationToken

**Status**: ACCEPTED AND IMPLEMENTED. **Supersedes ADR-014.**

**Context**: Three separate abort mechanisms existed: `Conductor.stream_abort`, `UnifiedRuntime.abort_flag`, and `AgentRuntime::CancellationToken`. ADR-014 rejected a unified token ("AtomicBool is sufficient"), but split mechanisms caused problems.

**Decision**: Single `CancellationToken` type shared via `Arc` between `Conductor`, `UnifiedRuntime`, and all execution modes.

See [adr/017-cancellation-token.md](adr/017-cancellation-token.md) for full details.

---

## ADR-018: WorkflowEventEnvelope

**Status**: ACCEPTED AND IMPLEMENTED

**Context**: `WorkflowEvent` variants had no discriminator to indicate which mode produced the event. The frontend couldn't route a `LlmToken` to the right panel.

**Decision**: Wrap every event in `WorkflowEventEnvelope { kind: WorkflowKind, #[serde(flatten)] event: WorkflowEvent }`. `EventBus` broadcasts envelopes.

See [adr/018-event-bus-envelope.md](adr/018-event-bus-envelope.md) for full details.

---

## ADR-019: Dual Session Storage (SQLite + Markdown)

**Status**: ACCEPTED AND IMPLEMENTED

**Context**: Sessions were SQLite-only. Users wanted human-readable copies. Bidirectional sync creates conflict risks.

**Decision**: SQLite is the single source of truth. After each save, automatically export to `.md` in `data/sessions/YYYY/MM/date-title.md`. No import from `.md`.

See [adr/019-session-storage-dual.md](adr/019-session-storage-dual.md) for full details.

---

## ADR-020: TerminalService Abstraction

**Status**: ACCEPTED AND IMPLEMENTED

**Context**: Frontend needed shell execution for an embedded terminal. Direct use of `tauri-plugin-shell` couples UI to implementation. PTY replacement would require frontend changes.

**Decision**: Backend `TerminalService` wraps `tauri-plugin-shell`. Frontend calls Tauri commands (`run_terminal`, `stream_terminal`, `kill_terminal`) — never imports the shell plugin directly.

See [adr/020-terminal-service.md](adr/020-terminal-service.md) for full details.