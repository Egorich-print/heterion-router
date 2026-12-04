# ADR-013: Centralized Permission Manager

**Дата:** 2026-07-10
**Статус:** Принято

## Контекст

Система выполняет операции с файловой системой, shell-команды и git-команды. Без централизованного контроля разрешений:
- LLM-агент мог выполнить произвольную команду
- Файловая система могла быть изменена за пределами проекта
- Отсутствовал интерфейс для пользовательского диалога разрешений

Ранее код создавал новые экземпляры `SqlitePermissionStore` в каждом методе (`update_permissions`, `add_trusted_root`, `get_trusted_roots`), что приводило к дублированию логики и риску рассинхронизации состояния.

## Решение

### PermissionManager

Центральный компонент, через который проходят все проверки разрешений. Хранит:
- `config: RwLock<PermissionConfig>` — текущая конфигурация (shell, filesystem, git уровни доступа)
- `trusted_roots: Vec<String>` — доверенные корневые директории
- `store: Option<Arc<dyn PermissionStore>>` — опциональное persistent-хранилище

### PermissionConfig

Три класса разрешений:
- **Shell**: `AllowList(commands)`, `Unrestricted`, `Denied`
- **Filesystem**: `ProjectOnly`, `ReadOnly`, `Unrestricted`
- **Git**: `Allow`, `Denied`, `AllowList(subcommands)`

### PermissionStore (trait)

Абстракция персистентного хранения:
- `SqlitePermissionStore` — реализация на SQLite
- В будущем: `JsonPermissionStore`, `CloudPermissionStore`

### Интеграция

```rust
ToolRegistry
    │
    └── Arc<PermissionManager>
               │
               ├── check_shell(command) → Allowed | Denied
               ├── check_filesystem(path) → Allowed | Denied
               ├── check_filesystem_write(path) → Allowed | Denied
               └── check_git(subcommand) → Allowed | Denied
                     │
                     ▼
                 ToolContext.permission
```

PermissionManager передаётся в `ToolContext` при каждом вызове инструмента. Инструмент **обязан** вызвать `ctx.permission.check_*()` перед выполнением операции.

### Загрузка и сохранение

- Загрузка: при старте `Conductor::new()` создаёт `SqlitePermissionStore`, загружает конфигурацию и trusted roots
- Сохранение: `PermissionManager::save()` через store
- Изменение при runtime: `PermissionManager::set_config()` c `RwLock` — конфигурация применяется без перезагрузки

### Удалённые anti-patterns

- Убрано создание `SqlitePermissionStore::open()` в каждом методе `Conductor`
- Store создаётся один раз и хранится в `PermissionManager`
- Конфигурация применяется атомарно через `RwLock`

## Последствия

- Положительные: единый механизм проверки, невозможность обойти через прямое создание store
- Отрицательные: `PermissionManager.check_filesystem()` и `check_filesystem_write()` читают `RwLock` при каждом вызове (минимальный overhead)
- Пользовательский интерфейс разрешений строится поверх `PermissionManager` и Tauri IPC с единым хранилищем
