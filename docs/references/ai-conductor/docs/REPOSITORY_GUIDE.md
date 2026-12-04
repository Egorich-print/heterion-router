# Repository Guide

> Как устроен репозиторий ai-conductor.

```
ai-conductor/
│
├── README.md              ← что это и как запустить
├── STATUS.md              ← текущее состояние
├── CHANGELOG.md           ← история изменений
├── CONTRIBUTING.md        ← правила для контрибьюторов
│
├── docs/
│   ├── REPOSITORY_GUIDE.md   ← этот файл
│   ├── architecture/         ← принципы, диаграммы, planned
│   ├── adr/                  ← архитектурные решения
│   ├── decisions/            ← крупные архитектурные решения
│   ├── project/              ← состояние, спринт, милестоуны
│   ├── guides/               ← гайды (adding mode, API, workflows)
│   └── system/               ← системный промпт
│
├── orchestrator/           ← Rust backend (conductor-core)
│   ├── src/
│   │   ├── ai/              ← LLM integrations
│   │   ├── api/             ← HTTP API (Axum)
│   │   ├── conductor/       ← orchestration core
│   │   ├── health/          ← health checks
│   │   ├── knowledge/       ← knowledge base
│   │   ├── metrics/         ← metrics
│   │   ├── permission/      ← permission manager
│   │   ├── providers/       ← model providers
│   │   ├── round_table/     ← multi-model discussion
│   │   ├── router/          ← task routing
│   │   ├── runtime/         ← task runtime
│   │   ├── swarm/           ← multi-agent mode
│   │   ├── tools/           ← tool registry
│   │   └── traits/          ← shared traits
│   └── tests/
│
├── conductor-tauri/        ← Tauri desktop app (Svelte)
│   ├── src/                 ← Svelte UI
│   └── src-tauri/           ← Rust Tauri backend
│
├── configs/                ← configuration templates
├── scripts/                ← utility scripts
├── assets/                 ← icons, images
├── data/                   ← SQLite databases (gitignored)
│
└── .opencode/              ← OpenCode config (gitignored)
```

## Куда что класть

| Что | Куда |
|-----|------|
| Архитектурное решение | `docs/adr/NNN-name.md` |
| Принцип/диаграмма | `docs/architecture/` |
| Текущий спринт | `docs/project/CURRENT_SPRINT.md` |
| Новый режим/агент | `docs/guides/ADDING_NEW_MODE.md` |
| Системный промпт | `docs/system/SYSTEM_PROMPT.md` |
| Исходники модуля | `orchestrator/src/{module}/` |
| UI-компонент | `conductor-tauri/src/` |
| Конфигурация | `configs/config.toml.example` |

## Что НЕ класть

- `.opencode/` — личная среда разработки (gitignored)
- `target/`, `node_modules/`, `dist/` — build artifacts (gitignored)
- `.env` — секреты (gitignored)
- Личные заметки — в Obsidian Vault
