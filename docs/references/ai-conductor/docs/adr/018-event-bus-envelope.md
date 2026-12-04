# ADR-018: WorkflowEventEnvelope

## Status
Accepted and implemented.

## Context
The `EventBus` (ADR-004) broadcast `WorkflowEvent` variants. Each variant contained `workflow_id` and `timestamp`, but there was no way to distinguish whether a `LlmToken` came from Chat, Swarm, Debate, or Mission. The frontend had no way to route events to the correct panel.

## Decision
Wrap every event in an envelope with a discriminator:

```rust
pub enum WorkflowKind {
    Chat,
    Swarm,
    Debate,
    Mission,
    Plan,
}

pub struct WorkflowEventEnvelope {
    pub kind: WorkflowKind,
    #[serde(flatten)]
    pub event: WorkflowEvent,
}
```

`EventBus` now broadcasts `WorkflowEventEnvelope` instead of bare `WorkflowEvent`. Every publish call specifies `kind`:

```rust
self.event_bus.publish(WorkflowKind::Swarm, WorkflowEvent::node_started(...));
```

The `#[serde(flatten)]` annotation ensures serialization produces a flat JSON: `{"kind": "swarm", "event_type": "node_started", ...}`.

## Consequences
- Frontend filters events by `kind` — one `"workflow-event"` subscription serves all modes
- No per-mode streaming code: LLM tokens for Swarm/Debate/Mission stream automatically via `exec_llm(kind)`
- Tauri `start_event_stream()` forwards envelopes as-is
