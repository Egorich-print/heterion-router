# Contributing

## Build

```bash
# Backend
cd orchestrator
cargo build

# Tauri app
cd conductor-tauri
npm install
npm run dev
```

## Architecture Rules

- Each module in `orchestrator/src/` is a self-contained domain
- Modules communicate through traits defined in `traits/`
- ADR must be written for any cross-module change
- Provider implementations live in `providers/`, not in `conductor/`

## Adding a Provider

1. Create a new module in `orchestrator/src/providers/`
2. Implement the `Provider` trait
3. Register the provider in the provider registry
4. Add configuration to `configs/config.toml.example`
5. Write tests in `orchestrator/tests/`

## Adding an Agent Mode

See `docs/guides/ADDING_NEW_MODE.md`

## ADR Policy

- Every architectural decision gets an ADR
- ADRs are numbered sequentially
- Number holes are intentional
- ADRs are never deleted or renumbered
