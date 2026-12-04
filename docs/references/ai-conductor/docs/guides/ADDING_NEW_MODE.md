# Adding a New Execution Mode

Checklist for adding a new mode to the Workflow Framework.

## 1. Define Config + Output

In `conductor/execution.rs`, add a variant to both enums:

```rust
// WorkflowConfig
WorkflowConfig::NewMode { field1, field2 }

// WorkflowOutput
WorkflowOutput::NewMode { result: NewModeResult }
```

## 2. Create WorkflowKind

In `events.rs`, no change needed — use existing `WorkflowKind` values or add one:

```rust
pub enum WorkflowKind {
    Chat, Swarm, Debate, Mission, Plan,
    // Add: NewMode,
}
```

## 3. Implement the Mode

Create a module or extend existing code:

```rust
pub struct NewMode {
    unified: Arc<UnifiedRuntime>,
}

impl NewMode {
    pub async fn execute(&self, ...) -> Result<NewModeResult, String> {
        let wf_id = format!("newmode-{}", ...);
        
        // Check abort
        if self.unified.cancel.is_cancelled() { return ...; }
        
        // Call LLM with kind
        let response = self.unified.exec_llm(
            model, messages, &mut ctx, WorkflowKind::NewMode
        ).await;
        
        // Publish node-level events (optional)
        self.unified.event_bus.publish(
            WorkflowKind::NewMode,
            WorkflowEvent::node_started(&wf_id, "node-1")
        );
        
        Ok(result)
    }
}
```

## 4. Add Dispatch Arm

In `conductor/execution.rs`, add to `Conductor::dispatch()`:

```rust
WorkflowConfig::NewMode { field1, field2 } => {
    let mode = NewMode::new(...);
    let result = mode.execute(field1, field2).await?;
    Ok(WorkflowOutput::NewMode { result })
}
```

## 5. Add Tauri Command (if needed)

If the mode has a dedicated UI entry, add a Tauri command in `app.rs`:

```rust
#[tauri::command]
async fn new_mode_task(
    field1: String,
    state: tauri::State<'_, AppState>,
) -> Result<NewModeResult, String> {
    let config = WorkflowConfig::NewMode { field1, ... };
    match state.conductor.execute(config).await? {
        WorkflowOutput::NewMode { result } => Ok(result),
        _ => Err("unexpected output".into()),
    }
}
```

## 6. Register in generate_handler!

Add the command name to `tauri::generate_handler![..., new_mode_task]` in `app.rs`.

---

## What You Get For Free

By using `WorkflowConfig` + `event_bus.publish(WorkflowKind::NewMode, ...)`:

| Feature | Auto? |
|---------|-------|
| `WorkflowStarted` / `WorkflowCompleted` events | ✅ (from `execute()`) |
| LLM token streaming | ✅ (`exec_llm` publishes to EventBus) |
| Abort via CancellationToken | ✅ (checked in `exec_llm_stream_inner`) |
| Frontend event filtering by `kind` | ✅ (envelope has `WorkflowKind`) |
| Tauri event forwarding | ✅ (`start_event_stream` already subscribed) |
| Session auto-save | ✅ (if you use SessionManager) |

## Example: How Debate Was Added

Before the framework, Debate needed its own abort, streaming, and events. After:

1. `WorkflowConfig::Debate` variant added
2. `RoundTable::discuss()` publishes `NodeStarted`, `NodeCompleted`, `WorkflowEvent::started/completed`
3. `exec_llm(..., WorkflowKind::Debate)` — token streaming works automatically
4. `cancel.is_cancelled()` checks added to the round/participant loops
5. Dispatch arm in `execute()` connects all of it

**No changes** to EventBus, CancellationToken, or Tauri layer were needed.
