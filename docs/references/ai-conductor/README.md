# Conductor — AI Agent Desktop

A local-first agentic runtime with a desktop GUI. Chat, plan, execute multi-step workflows, search code, and switch between LLM providers seamlessly.

## Architecture

```
┌─────────────────────────────────────────┐
│            Svelte + Tauri v2            │
│  Chat │ Agent │ Search │ Models │ Health │
└────────────────┬────────────────────────┘
                 │ IPC (invoke / events)
┌────────────────┴────────────────────────┐
│         Conductor (Rust core)           │
│  ┌─────────────┬────────────┬─────────┐ │
│  │ UnifiedRuntime │ Router  │ Planner │ │
│  ├─────────────┼────────────┼─────────┤ │
│  │ Provider 1  │ Provider 2│  ...    │ │
│  │ Groq/OpenR  │ Ollama    │ LiteLLM │ │
│  └─────────────┴────────────┴─────────┘ │
│  ┌─────────────────────────────────────┐│
│  │        EventBus (WorkflowEvent)     ││
│  └─────────────────────────────────────┘│
│  Session Manager │ Mission Runtime      │
└─────────────────────────────────────────┘
```

### Key subsystems

| Component | Description |
|---|---|
| **UnifiedRuntime** | DAG-based execution engine — LLM calls, tool execution, parallel branches, conditional logic |
| **EventBus** | `tokio::sync::broadcast` — single source of truth for all execution events (steps, tokens, errors, fallbacks) |
| **Router** | Model selection by capability profile (fast, quality, cheap, coding, local) |
| **Failover** | Automatic retry with exponential backoff + fallback to alternative providers on 429/5xx |
| **AgentPlanner** | LLM decomposes a task into a Workflow DAG and executes it (ReAct loop) |
| **SessionManager** | SQLite-persisted chat sessions with message history |
| **MissionRuntime** | Long-running agent workflows with pause/resume, approval, and persistence |
| **Swarm** | Multi-agent DAG execution with dependency tracking |
| **SearchBackend** | ripgrep + glob for codebase search |

### Event flow

All execution events (LLM tokens, tool calls, retries, provider fallbacks) flow through `EventBus`:

```
Provider.call_stream() → EventBus.publish() → Tauri events → Svelte UI
                                              → Logger
                                              → Metrics
                                              → (future: SQLite history, WebSocket)
```

## Quick start

### 1. Prerequisites

- Rust 1.80+
- Node.js 20+
- Tauri v2 system deps: [docs](https://v2.tauri.app/start/prerequisites/)
- (optional) Ollama running locally on port 11434

### 2. Configure providers

```toml
# ~/.config/conductor/config.toml
#
# At least one provider is required.
# Ollama is optional but recommended for local inference.

# API keys (set via env vars or config)
litellm_base_url = "http://127.0.0.1:4000"
litellm_api_key = "sk-..."

# Optional providers:
# export GROQ_API_KEY="gsk_..."
# export OPENROUTER_API_KEY="sk-or-..."
```

### 3. Run

```bash
cd conductor-tauri
npm install
cargo tauri dev
```

### 4. Build release

```bash
cd conductor-tauri
cargo tauri build
```

Binary will be in `conductor-tauri/src-tauri/target/release/bundle/`.

## Usage

### Chat

Select a model from the dropdown and type a message. Enable **Tools** to let the model search code, read/write files, run shell commands, and use git.

### Agent

Describe a complex task (e.g. "Find all TODOs in the codebase and create a summary"). The planner decomposes it into a multi-step workflow, executes it, and shows each step in the timeline.

### Search

Full-text ripgrep search across the project. Click a result to open a chat context.

### Models

Browse available models from all configured providers.

## Configuration

| Env var | Description |
|---|---|
| `OLLAMA_BASE_URL` | Ollama endpoint (default: `http://127.0.0.1:11434`) |
| `GROQ_API_KEY` | Groq API key |
| `OPENROUTER_API_KEY` | OpenRouter API key |
| `OLLAMA_UNLOAD_AFTER_MINUTES` | Unload idle Ollama models after N min (default: 10) |

## Provider support

| Provider | Status | Notes |
|---|---|---|
| Ollama | ✅ Full | Local inference, model unload |
| Groq | ✅ Full | Rate limit detection + auto-fallback |
| OpenRouter | ✅ Full | Free tier models |
| LiteLLM | ✅ Basic | Proxy for 100+ providers |
| OpenAI | 🔜 Planned | |
| Anthropic | 🔜 Planned | |

## Development

```bash
cargo test -p conductor-core
cargo check -p conductor-tauri
cd conductor-tauri && npx vite build
```

## License

MIT
