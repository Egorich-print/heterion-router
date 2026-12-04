# PLANNED ARCHITECTURE — Conductor

> **Purpose**: Architectural vision. Describes how Conductor should work after all planned work is complete.
> **Audience**: Future AI sessions and developers extending the platform.
> **Changes**: This document changes rarely. Never describe temporary workarounds here.

---

## Vision

Conductor is a desktop AI orchestration platform that routes LLM tasks to the optimal model across multiple providers. Its core differentiator is an intelligent, data-driven Router 2.0 that makes scheduling decisions like a Kubernetes scheduler — simultaneously weighing cost, latency, capability scores, health, error rates, context window, locality, and user-defined policies.

### Long-Term Goals
- Become the universal control plane for local and cloud LLMs
- Eliminate vendor lock-in through provider-agnostic architecture
- Provide observability into every decision and every dollar spent
- Support plugin-based extensibility for providers, tools, and routing policies

### Design Philosophy
- **All logic in Rust backend** — the GUI is a thin display layer with zero business logic
- **Single execution engine** — `UnifiedRuntime` is the only code path for every LLM call
- **Provider-agnostic** — all providers implement the same `Provider` trait; adding a new provider never requires changing Runtime or Router
- **Event-driven** — `EventBus` for decoupled communication between subsystems
- **Router as scheduler** — every LLM call goes through the Router; no hardcoded provider references anywhere
- **Single source of truth** — no duplicated provider lists, no stale copies, no inconsistent state

### Architecture Principles (Invariants)
1. **Runtime never sees a provider list.** The Runtime receives a resolved provider reference from the Router. It never chooses a provider.
2. **ProviderManager is the single source of truth.** No subsystem holds its own copy of the provider list. All access goes through `ProviderManager::get()` / `ProviderManager::list()`.
3. **All streaming goes through EventBus.** No direct Tauri emits from providers. The streaming pipeline is Provider → EventBus → Frontend.
4. **Every LLM call records complete metrics.** `cost_usd`, `input_tokens`, `output_tokens`, `latency_ms` are non-optional fields in every `ModelResponse`.
5. **Router decisions are fully explainable.** Every routing decision includes a per-factor breakdown showing why a model was chosen.
6. **No hardcoded platform paths.** Shell commands use `#[cfg]` for platform selection (sh on Unix, cmd.exe on Windows). Search uses native Rust libraries, not external binaries.
7. **No blocking I/O in async context.** All `std::fs` operations use `spawn_blocking` or `tokio::fs`.
8. **Zero-cost placeholders are never acceptable.** Instead of `cost_usd = 0.0`, the system uses `Option<f64>` and documents why the value is absent.

### Non-Goals
- Not a general-purpose workflow engine (DAG execution is limited to LLM orchestration patterns)
- Not a vector database or RAG framework (Knowledge Base is a user-facing feature, not a core dependency)
- Not a model training, fine-tuning, or hosting platform
- Not a replacement for Kubernetes or container orchestration
- Not a remote execution platform (SSH, Docker — deferred to post-v1)

---

## Component Architecture

### High-Level Structure

```
┌───────────────────────────────────────────────────────────────┐
│                    Frontend (Svelte + Tauri v2)                │
│  ChatView  Models  Benchmark  Providers  Cost  MindMap  KB   │
└────────────────────────┬──────────────────────────────────────┘
                         │ Tauri IPC (invoke + emit)
                         │
┌────────────────────────▼──────────────────────────────────────┐
│                     Conductor (Facade)                          │
│  Thin orchestrator — no business logic, only delegation        │
│  Owns: ProviderManager, Router, UnifiedRuntime, Developer...   │
└────┬──────┬──────┬──────┬──────┬──────┬──────┬──────┬─────────┘
     │      │      │      │      │      │      │      │
┌────▼┐ ┌──▼──┐ ┌─▼───┐ ┌▼────┐ ┌▼───┐ ┌▼────┐ ┌▼──┐ ┌▼─────────┐
│Prov │ │Router│ │Unif.│ │Health│ │Met. │ │  KB │ │Tool│ │Developer │
│Mgr  │ │  2.0 │ │Runt.│ │Mon.  │ │Store│ │  +  │ │Reg.│ │Runtime   │
└─────┘ └─────┘ └─────┘ └─────┘ └────┘ └─────┘ └───┘ └──┬───────┘
                              │                           │
                    ┌─────────┴──────────┐       ┌───────┴────────┐
                    ▼                     ▼       ▼                ▼
            ┌──────────────┐     ┌──────────────┐     ┌──────────────────┐
            │  Provider A   │     │  Provider B   │     │ PermissionManager │
            │ (Ollama, etc) │     │ (Groq, etc)   │     │  ├─ FileSystemTool│
            └──────────────┘     └──────────────┘     │  ├─ ShellRuntime  │
                                                       │  └─ GitTool       │
                                                       └──────────────────┘
```

### Responsibility Matrix

| Component | Owns | Does Not Own | Purpose |
|-----------|------|-------------|---------|
| Conductor | Everything at startup | Business logic | Thin facade; wiring and lifecycle |
| ProviderManager | Provider registry (IndexMap<ProviderId, Provider>) | HealthMonitor, ModelsDB | Register, unregister, list, snapshot |
| Router 2.0 | Model selection algorithm | Provider instances, pricing data | Score, rank, explain |
| UnifiedRuntime | Execution engine, ToolRegistry | Provider list, routing decisions | Execute LLM calls, tools, workflows |
| HealthMonitor | Per-model health state | Provider registration, metrics queries | Periodic checks, error tracking |
| MetricsStore | Usage records, cost aggregation | Model registry, health data | Record, query, aggregate |
| ModelsDB | Model registry, capability scores | Usage records, execution state | Seed, sync, score |
| ToolRegistry | Tool executor list | Model selection | Register, execute tools |
| EventBus | Event channel (broadcast) | Event processing | Publish, subscribe, streaming |

### Dependency Graph

```
Conductor
  ├── ProviderManager → Provider trait
  ├── Router → CapabilitySource (ModelsDB) + HealthMonitor + MetricsStore
  ├── UnifiedRuntime → Provider trait + ToolRegistry + EventBus + MetricsStore
  ├── HealthMonitor → Provider trait + MetricsStore
  ├── MetricsStore → SQLite
  ├── ModelsDB → SQLite
  ├── MissionRuntime → UnifiedRuntime + MissionStorage (SQLite)
  ├── Swarm → UnifiedRuntime
  ├── RoundTable → UnifiedRuntime
  ├── Planner → UnifiedRuntime
  ├── SessionManager → SessionStorage (SQLite)
  └── EventBus → tokio::sync::broadcast
```

### Communication Patterns
- **Synchronous calls**: Conductor → Router → CapabilitySource (for scoring)
- **Async calls**: Conductor → UnifiedRuntime.exec_llm() → Provider.call()
- **Event-driven**: UnifiedRuntime → EventBus.publish() → Frontend (via Tauri emit)
- **Shared state**: HealthMonitor via Arc<RwLock<HashMap>> (in-memory, fast, eventual consistency with SQLite)

---

## Runtime Architecture (Target)

### Desired Design

The `UnifiedRuntime` is a single execution engine. Its only responsibility is executing LLM calls and tools. It does NOT:
- Choose providers (delegated to Router)
- Maintain a provider list (delegated to ProviderManager)
- Store historical data (delegated to MetricsStore)
- Monitor health (delegated to HealthMonitor)

### Desired Interaction Flow

```
1. Conductor.route(task) → Router selects model → returns model_id + provider_id
2. Conductor.chat(model_id, messages) → UnifiedRuntime.exec_llm()
3. UnifiedRuntime resolves provider via ProviderManager.get(provider_id)
4. UnifiedRuntime calls Provider.call() / call_stream()
5. UnifiedRuntime publishes events via EventBus
6. UnifiedRuntime records metrics via MetricsStore.record_usage_detailed()
```

### Model Resolution (Desired)

```
fn resolve_model(&self, model_id: &str, ctx: &ExecutionContext) -> ResolvedProvider {
    let (provider_id, model_name) = parse_model_id(model_id);
    let provider = self.provider_manager.get(&provider_id)?;
    Some(ResolvedProvider { provider_id, model_name, provider })
}
```

The Runtime accepts a `ProviderManager` reference at construction time, not a `Vec<(ProviderId, Provider)>`.

### Budget Enforcement
- Checked before every LLM call (including retries)
- Max tokens, max cost (USD cents), max duration (seconds), max iterations
- On violation: `EventBus.publish(BudgetExceeded)` + error return
- Budget is part of `ExecutionContext`, not a standalone service

### Streaming
```
Provider.call_stream()
  → async_stream yields ModelStreamEvent { delta, done, tokens, error }
  → UnifiedRuntime wraps in EventBus events (LlmToken, LlmStepFinished)
  → EventBus → Tauri emit("stream-token") → Frontend
```

### Cancellation
- Shared `AtomicBool` abort flag
- Checked between tokens in streaming loop
- `Conductor.abort_stream()` sets flag
- EventBus publishes cancellation event

### Retry & Fallback (Desired)
1. **Layer 1**: Retry same provider (3 attempts, exponential backoff: 0.5s, 1s, 2s)
2. **Layer 2**: Same model on different provider (look up via ProviderManager)
3. **Layer 3**: Router.select_alternative(profile) → different model
4. All three layers go through the Router or ProviderManager — never direct provider access

---

## Provider Architecture (Target)

### Single Source of Truth

`ProviderManager` is the single registry. It owns an `IndexMap<ProviderId, Arc<dyn Provider>>`. No other subsystem holds a provider reference.

```rust
pub struct ProviderManager {
    providers: IndexMap<ProviderId, Arc<dyn Provider>>,
}

impl ProviderManager {
    pub fn register(&mut self, provider: Arc<dyn Provider>) -> bool;
    pub fn unregister(&mut self, id: &ProviderId) -> bool;
    pub fn get(&self, id: &ProviderId) -> Option<&Arc<dyn Provider>>;
    pub fn list(&self) -> Vec<&Arc<dyn Provider>>;
    pub fn snapshot(&self, ctx: &DashboardContext) -> DashboardSnapshot;
}
```

### Provider Lifecycle
1. **Construction**: Created by `ProviderBuilder` with config
2. **Registration**: `ProviderManager::register()` — the ONLY way to add a provider
3. **Discovery**: `ProviderManager::list()` / `get()` — the ONLY way to access providers
4. **De-registration**: `ProviderManager::unregister()` — for hot-reload
5. **Hot reload**: Unregister → re-create → register. EventBus publishes `ProviderChanged`.

### Configuration
- Config file: `config.toml` (optional, env vars override)
- Env vars: `OLLAMA_BASE_URL`, `LITELLM_BASE_URL`, `LITELLM_API_KEY`, `GROQ_API_KEY`, `OPENROUTER_API_KEY`, `ANTHROPIC_API_KEY`, `GEMINI_API_KEY`
- API keys: never in source code, never in git
- Future: encrypted storage with UI management

### Cloud vs Local
- Local providers (Ollama, LM Studio): `is_local = true`, zero cost
- Cloud providers (Groq, OpenRouter, Anthropic, Gemini): `is_local = false`, tracked cost
- Proxy providers (LiteLLM): cost depends on upstream

### Provider Trait (Stable)

```rust
#[async_trait]
pub trait Provider: Send + Sync {
    fn id(&self) -> ProviderId;
    fn name(&self) -> &str;
    async fn list_models(&self) -> Vec<String>;
    async fn call(&self, request: ModelRequest) -> ModelResponse;
    async fn call_stream(&self, request: ModelRequest) -> Pin<Box<dyn Stream<Item = ModelStreamEvent> + Send>>;
    async fn health(&self) -> bool;
    async fn unload_model(&self, _model: &str) -> bool { false }
}
```

---

## Router 2.0 Architecture (Target)

### Design

Router 2.0 is a weighted multi-factor scheduler. Its output is a ranked list of models with per-factor explanations.

### Scoring Factors

| Factor | Source | Weight Range | Description |
|--------|--------|-------------|-------------|
| `capability` | ModelsDB (benchmarks + seed scores) | 0.0 – 1.0 | How well the model matches the task profile |
| `health` | HealthMonitor | 0.0 – 1.0 | is_online * (1 - error_rate) |
| `latency` | HealthMonitor / MetricsStore | inverted ms | Recent average response time, normalized |
| `cost` | Model price * expected tokens | inverted $ | Estimated cost for the task |
| `context` | ModelsDB | bool | Required context ≤ available context |
| `locality` | Provider config | 0 or 1 | Local preferred for privacy |
| `load` | HealthMonitor (future) | 0.0 – 1.0 | Current congestion |

### Scoring Formula

```
score = Σ(wi * fi) * H * C * L

Where:
  wi = user/configurable weight for factor i
  fi = normalized factor value (0.0–1.0)
  H  = health_multiplier (1.0 if healthy, 0.3 if unhealthy)
  C  = cost_penalty (1.0 if within budget, decays above)
  L  = locality_bonus (1.05 if local and preferred)
```

### Explainability

Every routing decision includes:
```
Selected: ollama/qwen3:32b (score: 0.74)
  reasoning: +0.34 (weight 0.7 × score 0.9 × health 1.0)
  coding:    +0.18 (weight 0.5 × score 0.85 × health 1.0)
  speed:     -0.05 (penalty: latency 3200ms > threshold 2000ms)
  cost:      +0.00 (free, local model)
  health:    1.0 × (online, 2% error rate)
  total:     0.74

Alternatives:
  1. ollama/qwen3:8b   (0.52) — slower but cheaper
  2. groq/llama-3.3    (0.48) — faster but costs $0.01
```

### Fallback Chain
1. Same model on alternative provider (Ollama → LiteLLM)
2. Next best model from same routing profile
3. Different profile (balanced → fast → cheap)
4. User-configured emergency fallback

### Policy Engine (Future)
Users define rules:
- `never use cloud models`
- `if cost exceeds $0.05, switch to local`
- `for context > 100K tokens, only models with context_window ≥ 128K`
- `prefer models with error_rate < 5%`

### Profiles (Stable)
Named profiles each define capability weights + constraints:

| Profile | Weighted Capabilities | Max Cost | Max Latency | Allow Cloud |
|---------|----------------------|----------|-------------|-------------|
| `fast` | speed: 1.0 | None | 2000ms | No |
| `balanced` | reasoning: 0.7, coding: 0.7, general: 0.8, speed: 0.5 | $0.01 | 5000ms | Yes |
| `quality` | reasoning: 1.0, coding: 0.9, precision: 1.0 | $0.10 | 30000ms | Yes |
| `cheap` | speed: 0.8, general: 0.6 | $0.001 | 10000ms | Mixed |
| `local` | general: 1.0 | $0.00 | None | No |
| `offline` | general: 1.0 | $0.00 | None | No |

---

## Metrics Architecture (Target)

### Flow

```
Provider.call()
  → ModelResponse { content, input_tokens, output_tokens, duration_ms, success, error }
  → cost = ModelResponse.cost_usd(input_price, output_price)
  → UnifiedRuntime
    → MetricsStore.record_usage_detailed(model_id, tokens_input, tokens_output, duration_ms, success, cost_usd)
    → EventBus.publish(LlmStepFinished { tokens, duration_ms, success })
```

### Data Model

```
usage_records table:
  id          INTEGER PRIMARY KEY
  model_id    TEXT NOT NULL REFERENCES models(id)
  timestamp   TEXT DEFAULT (datetime('now'))
  tokens_input  INTEGER
  tokens_output INTEGER
  duration_ms   REAL
  success       INTEGER
  cost_usd      REAL

model_metrics table:
  model_id          TEXT PRIMARY KEY REFERENCES models(id)
  speed_tok_per_sec REAL
  latency_ms        REAL
  is_online         INTEGER
  is_loaded         INTEGER
  error_rate        REAL
  vram_mb           INTEGER
  last_used         TEXT
```

### Cost Calculation
```rust
pub fn cost_usd(&self, input_price_per_1k: Option<f64>, output_price_per_1k: Option<f64>) -> f64 {
    let in_price = input_price_per_1k.unwrap_or(0.0);
    let out_price = output_price_per_1k.unwrap_or(0.0);
    (self.input_tokens as f64 / 1000.0 * in_price)
        + (self.output_tokens as f64 / 1000.0 * out_price)
}
```

### Dashboard
- `CostDashboard`: total_cost, total_requests, total_tokens, avg_latency_ms, by_model, by_provider, top_expensive, forecast_cost_7d
- `ProviderStatus`: from ProviderManager.snapshot() + HealthMonitor data
- All values computed from SQLite queries — no placeholders

---

## Storage Architecture (Target)

### Single SQLite Database

All data in one database (`knowledge/conductor.db`):

| Table | Owned By | Purpose |
|-------|----------|---------|
| `models` | ModelsDB | Model registry, capability scores, prices |
| `model_metrics` | HealthMonitor (writes) / MetricsStore (reads) | Per-model health, runtime stats |
| `usage_records` | MetricsStore | Append-only cost/usage log |
| `sessions` | SessionManager | Chat session persistence |
| `missions` | MissionRuntime | Mission workflow persistence |
| `checkpoints` | MissionRuntime | Mission execution checkpoints |
| `benchmarks` | BenchmarkDB (future) | Third-party benchmark scores |

### Ownership Rules
- Each table has exactly one writer
- Readers may cross subsystem boundaries
- ModelsDB is the sole writer to `models` table
- MetricsStore is the sole writer to `usage_records`
- HealthMonitor is the sole writer to `model_metrics`
- Connection opened once, passed to all subsystems that need it

### Synchronization
- In-memory cache: `HealthMonitor` keeps an `Arc<RwLock<HashMap>>` for fast reads
- SQLite: persistent storage for Router 2.0 queries and Dashboard
- ModelsDB: in-memory capability scores reloaded on change

---

## Tool Architecture (Target)

### ToolDescriptor Metadata

Every tool publishes structured metadata at registration time via `Tool::descriptor()`:

```rust
pub struct ToolDescriptor {
    pub id: String,                    // Unique identifier, e.g. "fs", "search"
    pub name: String,                  // Human-readable, e.g. "File System"
    pub description: String,           // LLM-facing: what this tool does
    pub category: ToolCategory,        // Closed enum — no Custom variant
    pub parameters: Vec<ParameterDescriptor>,  // JSON Schema–like parameter metadata
    pub permissions: Vec<PermissionKind>,       // Required permissions
    pub supports_streaming: bool,      // Can yield intermediate results?
    pub supports_cancel: bool,         // Can be cancelled mid-execution?
    pub api_version: u32,              // Schema version for forward compatibility
    pub experimental: bool,            // Hide from default tool prompt (Browser, Docker, SSH, MCP)
}

pub enum ToolCategory { Filesystem, Search, Shell, Git, Network, CodeAnalysis, Build, Utility }

pub enum PermissionKind { FilesystemRead, FilesystemWrite, Shell, Git }

pub struct ParameterDescriptor {
    pub name: String,
    pub description: String,
    pub required: bool,
    pub param_type: ParamType,
}

pub enum ParamType { String, Integer, Float, Boolean, Array, Object, FilePath, DirectoryPath }
```

### Auto-Generated Tool Prompt

The LLM system prompt is never hardcoded. `PromptBuilder::build(descriptors)` generates it dynamically from `ToolRegistry::descriptors()`:

```
Available tools:
- fs (File System): Read, write, list files (experimental: false)
  parameters:
    operation: string (required) — "read" | "write" | "list" | "search" | ...
    path: filepath (required)
    content: string (optional) — for write operations
  permissions: [FilesystemRead, FilesystemWrite]

- search (Semantic/Text Search): Full-text and semantic search
  parameters:
    query: string (required)
    path: directory (optional) — scope search to directory
  permissions: [FilesystemRead]
```

`PromptBuilder` is a separate module so that per-model formatting can be added later without touching `ToolRegistry`:

| Mode | Module | When |
|------|--------|------|
| JSON prompt (current) | `PromptBuilder` | Phase 6B |
| OpenAI Tool Calling | `ToolFormatter` / provider adapter | Future |
| Anthropic Tool Use | `ToolFormatter` / provider adapter | Future |
| Gemini Functions | `ToolFormatter` / provider adapter | Future |

Tools with `experimental: true` are excluded from the default prompt (Browser, Docker, SSH, MCP).

### ToolRegistry Extensions

```rust
impl ToolRegistry {
    fn descriptors(&self) -> Vec<ToolDescriptor>;
    fn validate(&self) -> Result<()>;       // Startup integrity check
}
```

- `validate()` checks: no duplicate tool IDs, every registered tool has a descriptor, no circular dependencies.

### RuntimeEvent (Unified Events)

All runtime events flow through a single enum, never as raw tokens:

```rust
pub enum RuntimeEvent {
    AssistantToken(String),         // Model output token
    ToolOutput(String),             // Tool execution result (formatted)
    SystemMessage(String),          // System messages (fallback, errors, status)
    ToolStarted { tool: String, args: serde_json::Value },
    ToolFinished { tool: String, result: ToolExecutionResult },
    ModelFallback { from: String, to: String, reason: String },
    PermissionRequest { tool: String, action: String },
    Progress { current: u32, total: u32, message: String },
}
```

Three distinct content channels ensure the frontend never confuses model output with tool results or system messages:

| Variant | Content | Frontend Handling |
|---------|---------|-------------------|
| `AssistantToken` | Raw model output tokens | Append to current assistant message |
| `ToolOutput` | Formatted `[TOOL_RESULT]` block | Display in collapsible tool output block |
| `SystemMessage` | Fallback notices, status | Show as inline badge / notification |

Frontend subscribes to `RuntimeEvent` variants via EventBus + Tauri emit, not by parsing token content.

### ToolExecutionResult

Every tool execution returns a structured result that gets formatted into the LLM message context:

```rust
pub struct ToolExecutionResult {
    pub tool: String,
    pub operation: String,
    pub success: bool,
    pub duration_ms: u64,
    pub payload: serde_json::Value,
}
```

Formatted for LLM consumption as:

```
[TOOL_RESULT]
tool=fs
operation=read
path=Cargo.toml
status=success
----- CONTENT BEGIN -----
<file content>
----- CONTENT END -----
[/TOOL_RESULT]
```

The format is distinct enough that the LLM can parse it reliably, and structured enough that frontend can render it.

---

## Plugin Architecture (Future)

### Plugin Types

| Plugin Type | Trait | Registration Point | Purpose |
|-------------|-------|-------------------|---------|
| Provider | `Provider` | ProviderManager | New LLM backend |
| Tool | `Tool` | ToolRegistry | New tool for agent workflows |
| Policy | Policy trait | Router | Custom routing algorithm |
| Knowledge | DocumentParser | KnowledgeBase | New document format for RAG |

### SDK Design
- Stable Rust API with versioned traits
- Dynamic loading via `libloading` planned for v2
- All plugins register at startup via configuration
- Plugin manifests declare capabilities and dependencies

---

## Future Systems

### Knowledge Base + RAG
- Document indexing (PDF, Markdown, Code)
- Embedding generation via local models (nomic-embed-text)
- Vector search for semantic retrieval
- Context window management (truncation, summarization)

### Benchmark Database
- Import OpenRouter and Artificial Analysis benchmarks
- Per-model scores for reasoning, coding, math, vision, etc.
- Integration with Router scoring
- Historical benchmark tracking

### Observability Dashboard
- Structured tracing with request IDs
- Per-request flame graphs (Router → Provider → Tool)
- Cost allocation by project/user
- Real-time streaming stats (tokens/sec, cost/min)

### Streaming 2.0
- Live ETA estimation
- Running cost display during generation
- Per-token speed graph
- Abort with remaining cost summary

### API Gateway
- OpenAI-compatible API (`/v1/chat/completions`)
- Multi-tenant request queuing
- Rate limiting per API key
- Usage-based billing integration

---

## Development Principles

### Patterns to Follow
1. **Builder pattern** for complex initializations (Conductor, Router)
2. **Trait-based storage** — `MetricsStore` trait pattern for all storage backends
3. **DTO for snapshots** — `DashboardContext` pattern to prevent API signature growth
4. **ProviderId const variants** — compile-time safety for known providers
5. **spawn_blocking** for all filesystem operations in async context
6. **EventBus** for all streaming and cross-component notifications
7. **Single responsibility** — each subsystem does one thing and does it well

### Forbidden Patterns
1. **Duplicate provider lists** — never `Vec<(ProviderId, Arc<dyn Provider>)>` outside ProviderManager
2. **Hardcoded shell commands** — never `"sh"`, `"rg"`, `"fd"` without `#[cfg]` platform selection
3. **Bypassing the Router** — never `providers.first()` in Runtime code
4. **Blocking std::fs in async** — always use `spawn_blocking` or `tokio::fs`
5. **Holding `std::sync::MutexGuard` across `.await`** — use `tokio::sync::Mutex` or restructure
6. **Zero-cost placeholders** — never set `cost_usd = 0.0`, `latency_ms = 0.0`, `input_tokens = 0` without `Option<T>` and documentation
7. **Unused database connections** — never open a database handle and discard it
8. **Business logic in frontend** — all decisions in Rust backend

### Architectural Invariants
- Runtime.choose_provider() does NOT exist. Only Router selects providers.
- ProviderManager owns the complete provider list. No other struct stores providers.
- Every ModelResponse has real input_tokens, output_tokens, duration_ms.
- Every routing decision is explainable with factor breakdown.
- No platform-specific code without `#[cfg]` guard.