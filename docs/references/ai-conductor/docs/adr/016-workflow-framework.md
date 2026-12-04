# ADR-016: Unified Workflow Framework

## Status
Accepted and implemented.

## Context
Conductor had separate entry points for each execution mode: `chat()`, `chat_with_tools()`, `swarm()`, `round_table()`, `start_mission()`, `plan_and_execute()`. Each mode managed its own event publishing, abort, and streaming independently. Adding a new mode required duplicating infrastructure code.

## Decision
Create a unified execution framework:

```rust
pub enum WorkflowConfig {
    Chat { model, messages },
    Swarm { task },
    Debate { question, participants },
    Mission { id, workflow, context },
    PlanAndExecute { task },
}

pub enum WorkflowOutput {
    Chat { content, tokens, duration_ms },
    Swarm { result: SwarmResult },
    Debate { result: RoundTableResult },
    Mission { handle: MissionHandle, status: MissionStatus },
    PlanAndExecute { output: String },
}

impl Conductor {
    pub async fn execute(&self, config: WorkflowConfig) -> Result<WorkflowOutput, String>;
}
```

All modes now:
- Publish `WorkflowStarted` / `WorkflowCompleted` automatically
- Use the same `CancellationToken` for abort
- Stream events through the same `EventBus` with `WorkflowEventEnvelope`
- Old entry points preserved for backward compatibility

## Consequences
- New modes require only a `WorkflowConfig` variant + dispatch implementation
- Frontend filters by `kind: WorkflowKind` field — no per-mode event parsing
- Modularity: each mode's implementation (chat, swarm, debate, mission, plan) is independent
