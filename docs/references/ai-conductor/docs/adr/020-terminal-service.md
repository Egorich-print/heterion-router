# ADR-020: TerminalService Abstraction

## Status
Accepted and implemented.

## Context
The Tauri frontend needed shell execution capabilities for an embedded terminal. Using `tauri-plugin-shell` directly from the frontend tightly couples the UI to the shell implementation. Replacing it with a PTY-based terminal later would require changes in both frontend and backend.

## Decision
Create a `TerminalService` abstraction in the Rust backend:

```rust
pub struct TerminalService { ... }

impl TerminalService {
    pub async fn run(&self, app, command, args) -> Result<TerminalOutput, String>;
    pub async fn stream(&self, app, id, command, args) -> Result<(), String>;
    pub fn kill(&self, id: &str) -> Result<(), String>;
}
```

Implementation is backed by `tauri-plugin-shell`. The frontend calls Tauri commands (`run_terminal`, `stream_terminal`, `kill_terminal`) — never imports the shell plugin directly.

Events emitted:
- `terminal-output` — `{ id, type: "stdout"|"stderr", data }`
- `terminal-done` — `{ id, exit_code }`
- `terminal-error` — `{ id, error }`

## Consequences
- Frontend is decoupled from shell implementation
- PTY-based terminal can replace shell plugin without changing any Tauri commands
- Shell scope configured in Tauri capabilities (not plugin config)
- Running commands tracked by ID for `kill` support
