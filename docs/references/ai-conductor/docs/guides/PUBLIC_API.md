# Conductor Public API

## Unified Entry Point

```rust
impl Conductor {
    /// Execute any workflow mode through a single entry point.
    /// Automatically publishes WorkflowStarted/WorkflowCompleted events.
    pub async fn execute(
        &self,
        config: WorkflowConfig,
    ) -> Result<WorkflowOutput, String>;
}
```

## WorkflowConfig Variants

| Variant | Fields | Description |
|---------|--------|-------------|
| `Chat` | `model: String`, `messages: Vec<ChatMessage>` | Single LLM call with tool support |
| `Swarm` | `task: String` | Decompose task into DAG, execute concurrently |
| `Debate` | `question: String`, `participants: Vec<String>` | Multi-participant round-table discussion |
| `Mission` | `id: String`, `workflow: Workflow`, `context: ExecutionContext` | Long-running workflow with pause/resume |
| `PlanAndExecute` | `task: String` | Plan DAG workflow then execute it |

## WorkflowOutput Variants

| Variant | Fields | Description |
|---------|--------|-------------|
| `Chat` | `content`, `tokens`, `duration_ms` | LLM response text |
| `Swarm` | `result: SwarmResult` | DAG plan + outputs + errors per node |
| `Debate` | `result: RoundTableResult` | Rounds + participant responses |
| `Mission` | `handle: MissionHandle`, `status: MissionStatus` | Mission metadata + final status |
| `PlanAndExecute` | `output: String` | Agent planner output |

## Event Subscription

```rust
impl Conductor {
    /// Subscribe to all workflow events.
    /// Returns broadcast::Receiver<WorkflowEventEnvelope>.
    /// Each envelope has: { kind: WorkflowKind, #[serde(flatten)] event: WorkflowEvent }
    pub fn subscribe_events(
        &self,
    ) -> broadcast::Receiver<WorkflowEventEnvelope>;
}
```

## Cancellation

```rust
impl Conductor {
    // Public field — shared CancellationToken
    pub cancel: CancellationToken;
}

// Frontend calls abort_stream → conductor.cancel.cancel()
// All modes check cancel.is_cancelled() at appropriate boundaries
```

## Backward-Compatible Entry Points

These still work but internally delegate to the unified framework:

```rust
impl Conductor {
    pub async fn chat(&self, model: &str, messages: Vec<ChatMessage>) -> Result<ChatResult, String>;
    pub async fn chat_with_tools(&self, model: &str, messages: Vec<ChatMessage>) -> Result<ChatResult, String>;
    pub async fn swarm(&self, task: &str) -> SwarmResult;
    pub async fn round_table(&self, question: &str, participants: Vec<String>) -> RoundTableResult;
    pub async fn start_mission(&self, id, workflow, ctx) -> Result<ExecutionStatus>;
    pub async fn plan_and_execute(&self, task: &str) -> Result<String>;
}
```

## Session Management

```rust
impl Conductor {
    pub sessions: SessionManager;  // Public field
}

impl SessionManager {
    pub async fn create_session(&self, title: &str) -> SessionId;
    pub async fn list_sessions(&self) -> Vec<SessionSummary>;
    pub async fn get_session(&self, id: &SessionId) -> Option<Session>;
    pub async fn add_message(&self, id: &SessionId, msg: ChatMessage);
    pub async fn rename_session(&self, id: &SessionId, title: &str);
    pub async fn delete_session(&self, id: &SessionId);
    pub async fn search_sessions(&self, query: &str, limit: Option<usize>) -> Vec<SessionSearchResult>;
}
```

## Models & Capabilities

```rust
impl Conductor {
    pub async fn list_models(&self) -> Vec<ModelInfo>;
    pub async fn get_capabilities(&self) -> Vec<ModelCapability>;
    pub async fn get_model_prices(&self) -> Vec<(String, Option<f64>, Option<f64>)>;
    pub async fn health(&self) -> HashMap<String, ModelHealth>;
}
```

## Metrics

```rust
impl Conductor {
    pub async fn get_usage_records(&self, model_id, since, limit) -> Vec<UsageRecord>;
    pub async fn get_usage_summary(&self, since) -> Vec<UsageSummary>;
    pub fn dashboard(&self) -> DashboardSnapshot;
    pub async fn get_cost_dashboard(&self, since) -> CostDashboard;
}
```

## Tool Execution

```rust
impl Conductor {
    pub async fn execute_tool(&self, tool_name: &str, request: ToolRequest) -> ToolResponse;
    pub async fn search(&self, pattern, path) -> Vec<Value>;
    pub async fn search_glob(&self, pattern) -> Vec<String>;
    pub async fn git(&self, command: &str) -> String;
    pub fn scan_mindmap(&self, project_root: Option<String>) -> MindMapGraph;
}
```
