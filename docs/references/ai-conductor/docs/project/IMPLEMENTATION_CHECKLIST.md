# Implementation Checklist — Phase 6B

> **Purpose**: Concrete task completion tracker for the current phase.
> **Usage**: Tick items as they are implemented. Run all verification steps before declaring a task done.

---

## P0 — Tool Metadata & Wiring

- [ ] **ToolDescriptor** struct in `permission/types.rs` with: `id`, `name`, `description`, `category`, `parameters`, `permissions`, `supports_streaming`, `supports_cancel`, `api_version`, `experimental`
- [ ] **ToolCategory** enum: `Filesystem`, `Search`, `Shell`, `Git`, `Network`, `CodeAnalysis`, `Build`, `Utility`
- [ ] **PermissionKind** enum: `FilesystemRead`, `FilesystemWrite`, `Shell`, `Git`
- [ ] **ParameterDescriptor** struct: `name`, `description`, `required`, `param_type`
- [ ] **ParamType** enum: `String`, `Integer`, `Float`, `Boolean`, `Array`, `Object`, `FilePath`, `DirectoryPath`
- [ ] **Tool::descriptor()** — trait method returning `ToolDescriptor`
- [ ] **FileSystemTool::descriptor()**
- [ ] **SearchTool::descriptor()**
- [ ] **ShellRuntime::descriptor()**
- [ ] **GitTool::descriptor()**
- [ ] **EchoTool::descriptor()**

## P0 — PromptBuilder & ToolRegistry

- [ ] **PromptBuilder** module with `fn build(descriptors: &[ToolDescriptor]) -> String`
- [ ] **ToolRegistry::descriptors()** — returns all registered tool descriptors
- [ ] **ToolRegistry::validate()** — startup integrity: no duplicate IDs, every tool has descriptor

## P0 — ToolExecutionResult

- [ ] **ToolExecutionResult** struct in `permission/types.rs`: `tool`, `operation`, `success`, `duration_ms`, `payload`
- [ ] **[TOOL_RESULT]** formatter function
- [ ] Tool results formatted into chat message context

## P0 — chat_with_tools() Wiring

- [ ] `run_stream_chat()` in `app.rs` calls `cond.chat_with_tools()` instead of `cond.chat()`
- [ ] Auto-generated prompt from `PromptBuilder::build(descriptors)` injected into system message
- [ ] Tool names match registered tools (`fs`, `search`, `shell`, `git`), not old hardcoded names
- [ ] RuntimeEvent stream includes `AssistantToken`, `ToolOutput`, `SystemMessage`
- [ ] Frontend handles `AssistantToken` (append to message), `ToolOutput` (collapsible block), `SystemMessage` (badge/notification)

## P0 — Integration Test

- [ ] Test: `read_file` via tool call chain
- [ ] Test: `search` via tool call chain
- [ ] Test: `git_status` via tool call chain
- [ ] All tests pass with `cargo test`

## P0 — APK Signing & Icons

- [ ] Copy macOS `.icns` → `src-tauri/icons/` as primary source
- [ ] `cargo tauri icon` generates all platform icons
- [ ] Debug APK signed with `apksigner` + `debug.keystore`
- [ ] Bundled artifacts in `dist/` (android, macos)
- [ ] APK installs on Nothing Phone (2) Android 16

## P1 — UI Fixes

- [ ] `\u2026` → `…` in all Svelte files (ChatView.svelte:427, App.svelte:184,229,308,314)
- [ ] Desktop layout centered with `max-width` constraint
- [ ] `formatSteps()` removed from assistant message content (ChatView.svelte:223-224)
- [ ] ModelFallback emits `SystemMessage` RuntimeEvent, not raw token

## P1 — Documentation

- [ ] TEST_SCENARIOS.md

## Verification (run after all P0)

- [ ] `cargo check` — zero errors
- [ ] `cargo clippy` — only pre-existing warnings
- [ ] `cargo test` — all pass
- [ ] `cargo fmt` — no formatting issues
- [ ] `npm run build` — frontend builds cleanly
- [ ] `cargo tauri build --target aarch64-apple-darwin` — macOS .app + .dmg
- [ ] `cargo tauri android build --target aarch64` — debug APK signed
