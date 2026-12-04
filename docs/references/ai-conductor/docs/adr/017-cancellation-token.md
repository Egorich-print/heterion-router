# ADR-017: Unified CancellationToken

## Status
Accepted and implemented. **Supersedes ADR-014** (Cancel via Shared AtomicBool).

## Context
Three separate abort mechanisms existed:
1. `Conductor.stream_abort: Arc<AtomicBool>` — set by frontend's `abort_stream` command
2. `UnifiedRuntime.abort_flag: Arc<AtomicBool>` — checked in `exec_llm_stream_inner`
3. `AgentRuntime::CancellationToken` — a local `Arc<AtomicBool>` per agent

ADR-014 had rejected `tokio::sync::CancellationToken` for simplicity, but having split mechanisms caused problems: abort in one layer wasn't visible in another, and adding abort to new modes (Swarm, Debate) required extracting `abort_flag` from `UnifiedRuntime`.

## Decision
Replace all three with a single `CancellationToken`:

```rust
#[derive(Clone)]
pub struct CancellationToken {
    cancelled: Arc<AtomicBool>,
}

impl CancellationToken {
    pub fn reset(&self);
    pub fn cancel(&self);
    pub fn is_cancelled(&self) -> bool;
}
```

The `Conductor` and `UnifiedRuntime` share the same `CancellationToken` instance via `Arc`. All execution modes (Chat, Swarm, Debate, Mission, Plan) and the agent loop check `cancel.is_cancelled()` at appropriate boundaries.

## Consequences
- One abort call (`cancel.cancel()`) stops ALL active workflows
- Per-workflow abort possible in future (store token-per-run in `WorkflowRunStorage`)
- Tauri `abort_stream` command simply calls `conductor.cancel.cancel()`
- `cancel.reset()` restores the token for the next `run_stream_chat`
