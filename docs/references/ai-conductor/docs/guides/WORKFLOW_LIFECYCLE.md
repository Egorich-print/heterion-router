# Workflow Lifecycle

## States

```
                        ┌─────────────────┐
                        │  WorkflowStarted│
                        └────────┬────────┘
                                 │
                    ┌────────────┼────────────┐
                    ▼            ▼            ▼
              ┌──────────┐ ┌──────────┐ ┌──────────┐
              │ NodeStart│ │ NodeStart│ │ NodeStart│
              └────┬─────┘ └────┬─────┘ └────┬─────┘
                   │             │             │
              ┌────▼─────┐ ┌────▼─────┐ ┌────▼─────┐
              │NodeFinish│ │NodeFinish│ │NodeFinish│
              └────┬─────┘ └────┬─────┘ └────┬─────┘
                   │             │             │
                    └────────────┼────────────┘
                                 │
                        ┌────────▼────────┐
                        │WorkflowCompleted│
                        └─────────────────┘

  At any point: CancellationToken → WorkflowError
```

## Event Sequence

Every execution mode produces the same event sequence:

```
WorkflowStarted
    ├── NodeStarted("round-1")
    │   ├── LlmStepStarted
    │   ├── LlmToken (streaming)
    │   ├── LlmToken
    │   ├── LlmStepFinished
    │   ├── NodeStarted("round-1/participant-A")
    │   │   ├── LlmStepStarted
    │   │   ├── LlmToken ...
    │   │   └── LlmStepFinished
    │   ├── NodeCompleted("round-1/participant-A")
    │   └── NodeCompleted("round-1")
    ├── NodeStarted("round-2")
    │   └── ...
    └── WorkflowCompleted
```

## Mode-Specific Details

| Kind | Nodes represent | Token source |
|------|----------------|-------------|
| Chat | tool calls | `exec_llm_with_tools` |
| Swarm | DAG tasks | `exec_llm` per node |
| Debate | rounds, participants | `exec_llm` per participant |
| Mission | workflow DAG nodes | `exec_llm` per node |
| Plan | planning steps | `exec_llm` for plan generation |

## Abort

At any point, `cancel.cancel()` triggers:
1. `exec_llm_stream_inner` returns `Err("Stream aborted")`
2. All mode loops (`execute()` in Swarm/Debate/Mission) break
3. `WorkflowError` event is published with the error message
4. `WorkflowCompleted` is **not** published for aborted runs

## Error Handling

- Node-level errors → `NodeError` event → execution continues with next node
- Budget exceeded → `BudgetExceeded` event → execution stops
- LLM retries (3 attempts + fallback providers) → `ModelFallback` events
- Unrecoverable errors → `WorkflowError` event → execution stops
