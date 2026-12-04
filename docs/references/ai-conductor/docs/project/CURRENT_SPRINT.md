# Current Sprint — Conductor

> **Purpose**: Summarize the current engineering milestone.
> **Duration**: ~1 week
> **Focus**: Fix agent tool access, implement ToolDescriptor, auto-generate tool prompts, sign APK.

---

## Sprint Goal

Make the agent loop actually work. After this sprint:
- `run_stream_chat()` calls `chat_with_tools()` instead of plain `chat()`
- Tool descriptions are auto-generated from `ToolRegistry` via `ToolDescriptor`
- Tool results are structured for LLM comprehension (`[TOOL_RESULT]` format)
- Debug APK is signed and installable on Nothing Phone (2)
- Integration tests verify the full tool call chain

---

## Architecture Changes

### ToolDescriptor (in `permission/types.rs`)

```rust
pub struct ToolDescriptor {
    pub id: String,
    pub name: String,
    pub description: String,
    pub category: ToolCategory,
    pub parameters: Vec<ParameterDescriptor>,
    pub permissions: Vec<PermissionKind>,
    pub supports_streaming: bool,
    pub supports_cancel: bool,
}

pub enum ToolCategory { Filesystem, Search, Shell, Git, Network, CodeAnalysis, Build, Utility }
pub enum PermissionKind { FilesystemRead, FilesystemWrite, Shell, Git }
```

### ToolRegistry extends

```rust
impl ToolRegistry {
    fn descriptors(&self) -> Vec<ToolDescriptor>;
    fn validate(&self) -> Result<()>;       // startup integrity check
}
```

### PromptBuilder (new module)

```rust
impl PromptBuilder {
    fn build(descriptors: &[ToolDescriptor]) -> String;
}
```
Separated from ToolRegistry so that per-model formatting (OpenAI Tool Calling, Anthropic Tool Use, Gemini Functions) can be added without changing the registry.

### RuntimeEvent (unified events)

```rust
enum RuntimeEvent {
    AssistantToken(String),         // Model output token
    ToolOutput(String),             // Tool execution result (formatted)
    SystemMessage(String),          // System messages (fallback, errors, status)
    ToolStarted { tool: String, args: Value },
    ToolFinished { tool: String, result: ToolExecutionResult },
    ModelFallback { from: String, to: String, reason: String },
    PermissionRequest { tool: String, action: String },
    Progress { current: u32, total: u32, message: String },
}
```

### Tool Execution Result (for LLM context)

```rust
pub struct ToolExecutionResult {
    pub tool: String,
    pub operation: String,
    pub success: bool,
    pub duration_ms: u64,
    pub payload: serde_json::Value,
}
// Formatted as:
// [TOOL_RESULT]
// tool=fs
// operation=read
// path=Cargo.toml
// status=success
// ----- CONTENT BEGIN -----
// <content>
// ----- CONTENT END -----
// [/TOOL_RESULT]
```

---

## Success Criteria

- [x] SearchTool + GitTool migrated to Tool trait
- [x] conductor/tools.rs removed (old search/git bypass methods)
- [x] PermissionManager holds Arc<dyn PermissionStore>
- [x] ADR-012 (Unified Tool Registry)
- [x] ADR-013 (Centralized Permission Manager)
- [ ] ToolDescriptor struct + ToolCategory + PermissionKind + ParameterDescriptor + api_version + experimental
- [ ] Tool::descriptor() on all 5 tools (FileSystem, Search, Shell, Git, Echo)
- [ ] ToolRegistry::descriptors() + validate() + PromptBuilder::build(descriptors)
- [ ] ToolExecutionResult struct (with duration_ms) + [TOOL_RESULT] formatter
- [ ] `run_stream_chat()` calls `chat_with_tools()` with auto-generated prompt
- [ ] Integration test: read_file, search, git_status
- [ ] Debug APK signed + icons generated via `cargo tauri icon`
- [ ] `\u2026` → `…` in all Svelte files
- [ ] Desktop layout audit + fix
- [ ] `formatSteps()` removed from message content
- [ ] ModelFallback moved to RuntimeEvent (not token stream)

---

## Current Priorities

| Priority | Task | Effort |
|----------|------|--------|
| P0 | ToolDescriptor + ToolCategory + ParameterDescriptor + api_version + experimental | 2 hours |
| P0 | Tool::descriptor() in all 5 tools | 2 hours |
| P0 | ToolRegistry::descriptors() + validate() + PromptBuilder | 2 hours |
| P0 | ToolExecutionResult struct + [TOOL_RESULT] formatter | 1 hour |
| P0 | chat_with_tools() wired to streaming | 1 hour |
| P0 | Integration test (tool call chain) | 2 hours |
| P0 | Debug APK sign + icons | 1 hour |
| P1 | \u2026 fix + layout audit | 1 hour |
| P1 | TEST_SCENARIOS.md | 1 hour |
| P2 | formatSteps removal + ModelFallback event | 2 hours |

---

## Completion Checklist

- [ ] `cargo check` — zero errors
- [ ] `cargo clippy` — only pre-existing warnings
- [ ] `cargo test` — all pass (including new integration tests)
- [ ] `npm run build` — frontend builds cleanly
- [ ] `cargo tauri build --target aarch64-apple-darwin` — macOS .app + .dmg
- [ ] `cargo tauri android build --target aarch64` — debug APK signed
- [ ] APK installs on Nothing Phone (2) Android 16
