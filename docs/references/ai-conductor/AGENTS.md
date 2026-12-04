# AGENTS.md — ai-conductor

> Карточка собрана 2026-12-01 из README/STATUS/docs, а не по памяти. Проверяй факты файлом;
> при расхождении прав файл, а не карточку.

## Что это

Local-first агентный рантайм: Rust-ядро conductor-core (DAG-исполнение, EventBus, роутер моделей, планировщик, swarm) и десктоп на Svelte/Tauri v2.

## Состояние

STATUS.md от 2026-07-28: «architecture foundation complete»; последний коммит в тот же день — 4 месяца без движения, дерево грязное (App.svelte, planner.rs).

- Стек: rust
- Git: — · ветка `main` · последний коммит 2026-07-28

## С чего начать

1. `README.md, docs/project/STATE.md, orchestrator/src`

## Команды

```bash
cargo test -p conductor-core | cargo check -p conductor-tauri | cd conductor-tauri && cargo tauri dev
```

## Где что лежит

| Путь | Что это |
|---|---|
| `assets/` | ресурсы |
| `conductor-tauri/` | каталог (10 объектов) |
| `configs/` | каталог (2 объектов) |
| `data/` | данные |
| `docs/` | документация (карта: docs/INDEX.md) |
| `media/` | скриншоты и демо |
| `orchestrator/` | каталог (6 объектов) |
| `scripts/` | скрипты сборки/проверок |

## Документация

docs/REPOSITORY_GUIDE.md, docs/adr/ (ADR-001…020), docs/project/CURRENT_SPRINT.md; журнал — STATUS.md и roadmap.md.

- `docs/INDEX.md` — карта всех документов проекта
- `docs/history/` — журналы сессий и handoff (растёт, здесь не дублируется)
- Vault: `~/Documents/Obsidian Vault/Projects/ai-conductor/`

## Правила

- Секретов в репозитории нет: ключи — вне рабочего дерева (0600).
- Не выдумывать числа и статусы: указывать файл-источник.
- Push только после подтверждения владельца; коммиты — по факту работы.
- Журналы и длинные разборы — в `docs/history/`, не в корень и не сюда.

## Известные проблемы

Четыре параллельных статуса (STATUS.md, roadmap.md, docs/project/STATE.md, IMPLEMENTATION_CHECKLIST.md); нет AGENTS.md; media/ untracked.
