# Карта документации — ai-conductor

> Обновлено: 2026-12-01. Сгенерировано `Tools/project-scaffold.py`.
> Правило: новый документ появляется здесь в тот же день.

## Вход в проект

| Документ | Заголовок | Размер | Когда читать |
|---|---|---|---|
| `INDEX.md` | Карта документации — ai-conductor | 3 KB | — |
| `README.md` | Conductor — Project Documentation | 2 KB | — |
| `REPOSITORY_GUIDE.md` | Repository Guide | 3 KB | — |

## adr/

| Документ | Заголовок | Размер | Когда читать |
|---|---|---|---|
| `001-opencode.md` | ADR-001: OpenCode как единый интерфейс | 898 B | — |
| `002-litellm.md` | ADR-002: LiteLLM как единый gateway к моделям | 936 B | — |
| `003-models.md` | ADR-003: Выбор моделей | 2 KB | — |
| `004-agents.md` | ADR-004: Агентная архитектура | 1 KB | — |
| `005-benchmarks.md` | ADR-005: Результаты бенчмарка моделей | 5 KB | — |
| `012-unified-tool-registry.md` | ADR-012: Unified Tool Registry | 2 KB | — |
| `013-centralized-permission-manager.md` | ADR-013: Centralized Permission Manager | 3 KB | — |
| `016-workflow-framework.md` | ADR-016: Unified Workflow Framework | 1 KB | — |
| `017-cancellation-token.md` | ADR-017: Unified CancellationToken | 1 KB | — |
| `018-event-bus-envelope.md` | ADR-018: WorkflowEventEnvelope | 1 KB | — |
| `019-session-storage-dual.md` | ADR-019: Dual Session Storage (SQLite + Markdown) | 1 KB | — |
| `020-terminal-service.md` | ADR-020: TerminalService Abstraction | 1 KB | — |
| `README.md` | Architecture Decision Records | 693 B | — |

## architecture/

| Документ | Заголовок | Размер | Когда читать |
|---|---|---|---|
| `DIAGRAM.md` | Architecture Diagram | 2 KB | — |
| `PLANNED.md` | PLANNED ARCHITECTURE — Conductor | 25 KB | — |
| `PRINCIPLES.md` | Architecture Principles | 2 KB | — |

## decisions/

| Документ | Заголовок | Размер | Когда читать |
|---|---|---|---|
| `ARCHITECTURE_DECISIONS.md` | Architecture Decision Records — Conductor | 24 KB | — |

## guides/

| Документ | Заголовок | Размер | Когда читать |
|---|---|---|---|
| `ADDING_NEW_MODE.md` | Adding a New Execution Mode | 3 KB | — |
| `PUBLIC_API.md` | Conductor Public API | 4 KB | — |
| `WORKFLOW_LIFECYCLE.md` | Workflow Lifecycle | 3 KB | — |

## project/

| Документ | Заголовок | Размер | Когда читать |
|---|---|---|---|
| `CURRENT_SPRINT.md` | Current Sprint — Conductor | 4 KB | — |
| `IMPLEMENTATION_CHECKLIST.md` | Implementation Checklist — Phase 6B | 3 KB | — |
| `STATE.md` | PROJECT STATE — Conductor | 43 KB | — |

## system/

| Документ | Заголовок | Размер | Когда читать |
|---|---|---|---|
| `SYSTEM_PROMPT.md` | System Prompt: AI Conductor Developer | 11 KB | — |

## Куда писать

- Журнал сессии / handoff → `docs/history/YYYY-MM-DD-<тема>.md`
- Решение → `docs/adr/NNNN-<слаг>.md`
- Текущее состояние → `STATUS.md` (новое сверху)
