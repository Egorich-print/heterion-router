# ADR-012: Unified Tool Registry

**Дата:** 2026-07-10
**Статус:** Принято

## Контекст

В системе существовало два параллельных механизма выполнения инструментов:
- `ToolExecutor` trait с `DeveloperRuntime` (старый)
- `Tool` trait с `ToolRegistry` (новый)

Также часть системных операций (Git, Search через rg/fd) выполнялась напрямую через Tauri IPC, минуя оба механизма. Это создавало архитектурный риск, так как PermissionManager мог быть обойдён.

## Решение

Установить `ToolRegistry` как единственную точку входа для всех операций с системой.

### Архитектура

```
Tauri IPC / Agent
    │
    ▼
execute_tool(tool_name, request)
    │
    ▼
ToolRegistry.execute(tool_name, request)
    │
    ├── ToolContext (с &PermissionManager)
    │
    ▼
Tool::execute(ctx, request)
    │
    ├── PermissionManager.check_*()
    │
    ▼
OS (Command, fs, git)
```

### Ключевые изменения

1. Удалён `ToolExecutor` trait и `DeveloperRuntime`
2. Все инструменты реализуют единый `Tool` trait:
   - `FileSystemTool` — чтение/запись/копирование/удаление/список файлов
   - `ShellRuntime` — выполнение shell-команд
   - `GitTool` — выполнение git-команд
   - `SearchTool` — поиск через rg/fd
   - `EchoTool` — тестовый инструмент
3. `ToolRegistry` хранит `Vec<Box<dyn Tool + Send + Sync>>` и `Option<Arc<PermissionManager>>`
4. Каждый вызов проходит через `ToolContext`, содержащий ссылку на `PermissionManager`
5. `Conductor::execute_tool()` — единый публичный метод для Tauri IPC и внутренних вызовов
6. Удалены прямые IPC-команды `search`, `search_glob`, `git` — они перенаправлены через `execute_tool()`

### Удалённые файлы

- `orchestrator/src/conductor/tools.rs` — `Conductor::search()`, `Conductor::git()`
- `orchestrator/src/traits/search.rs` — `SearchBackend`, `RipgrepBackend`

### Созданные файлы

- `orchestrator/src/tools/search.rs` — `SearchTool`

## Последствия

- Положительные: единая точка аудита, PermissionManager невозможно обойти, упрощение архитектуры
- Отрицательные: небольшой overhead на диспетчеризацию через ToolRegistry (один dynamic dispatch)
- Миграция: все новые инструменты обязаны реализовывать `Tool` trait и регистрироваться в `ToolRegistry`
