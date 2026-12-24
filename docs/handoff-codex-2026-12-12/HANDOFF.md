# Хендофф: ChatGPT/Codex часть heterion-router

Дата: 2026-12-12, 01:05 MSK. Состояние дерева: ветка с базой `039d389`,
незакоммиченные правки (см. «Что не трогать»).

## 1. UI: добавление Codex-аккаунта из native GPUI (сделано, не закоммичено)

Файл: `desktop/gpui/src/views/providers.rs` (+153/−4).

| Что | Где |
|---|---|
| `CodexLoginRequest` `{method, name}` | `providers.rs:209` |
| `CodexLoginStart` `{login_id, auth_url}` | `providers.rs:215` |
| `CodexLoginStatus` `{state, email, error}` | `providers.rs:221` |
| Состояние `codex_login_id`, `codex_login_busy` | `providers.rs:290-292` |
| `add_codex_account()` | `providers.rs:995` |
| `poll_codex_login(delay)` | `providers.rs:1041` |
| Кнопка `Add Codex account` | `providers.rs:1320-1335` |

Поведение: кнопка вызывает `POST /api/connections/oauth/codex/start` с
`{"method":"browser","name":""}`, открывает `auth_url` через
`gpui::App::open_url`, затем опрашивает `GET /api/connections/oauth/codex/{login_id}`
раз в 2 с. На `connected` — notice «…restart the gateway to add it to the active pool»,
`restart_pending = true`, `refresh()`. На `failed`/`expired` — ошибка в баннер.
Кнопка заблокирована, пока вход идёт.

Проверено:

```sh
cargo fmt --manifest-path desktop/gpui/Cargo.toml -- --check        # чисто
cargo clippy --manifest-path desktop/gpui/Cargo.toml --all-targets -- -D warnings  # чисто
```

**Не проверено:** `cargo test --manifest-path desktop/gpui/Cargo.toml` — последний
прогон не завершился за 300 с (остановился на компиляции крейта). До последней
правки в этой же работе проходили 467 тестов. Визуально в живом приложении кнопка
тоже не проверялась: входы выполнялись через admin-API, а не через UI.

## 2. Пять аккаунтов реально подключены

| Имя | connection id |
|---|---|
| chatgpt-6 | `codex-eec859f7289f32…` |
| chatgpt-7 | `codex-e5f3b88a905a2d…` |
| chatgpt-8 | `codex-7efb870a267679…` |
| chatgpt-9 | `codex-ab9183a2b9a4d1…` |
| chatgpt-10 | `codex-0c468f6d0a2efd…` |

Все: `priority = 10`, `is_active = 1`, egress прямой (без `proxy_url`),
`access_token`/`refresh_token` лежат как `enc:v1:…`, `provider_specific_data`
содержит `account_id`. Дедупликация идёт по `account_id`
(`codex_login.rs:630-639`), поэтому повторный вход тем же аккаунтом обновляет
строку, а не создаёт дубль.

Входы выполнялись browser-flow по одному (в процессе допустим только один
pending login, `ensure_free`, `codex_login.rs:365-379`); имя передавалось явно.

## 3. Живой пул после рестарта (уже выполнено)

- `POST /api/restart` (launchd-метка `com.heterion.router`).
- `started_unix` 1797011016 → 1797026554, то есть 01:02:34 MSK.
- Лог: `backend available: codex accounts=10 rotation=QuotaFailover`,
  `sticky rotation resumes … index=2 connection=codex-1cbbaf…` (chatgpt-3).
- Первый трафик: `chatgpt-3` 429 → `chatgpt-5` 429 → активным стал `chatgpt-8`,
  два запроса `gpt-6.2-astra` вернули 200 (01:02:47 и 01:02:54).
- `key_value` `codex/active_connection` = `codex-7efb87…` (chatgpt-8).

Важно для той сессии: рестарт выполнен по прямому указанию владельца, уже после
того как она была прервана крашем рантайма. Пул теперь 10, а не 5.

## 4. Как устроена ротация (чтобы не «чинить» не то)

- Режим по умолчанию — `Rotation::QuotaFailover` (`codex.rs:74-84`): один активный
  аккаунт обслуживает всё, пока не станет непригоден. Переключается
  `HETERION_ROUTER_CODEX_ROTATION=round_robin`.
- Курсор липкий (`codex.rs:437-462`), сохраняется в `key_value`
  (`main.rs:519-529`) и восстанавливается после рестарта.
- Порядок пула — `priority DESC, id ASC` (`repos.rs:89`): при равном приоритете
  порядок задаёт id, а не порядок добавления.
- Soft-stop: заголовок `x-codex-primary-used-percent >= 95` ставит паузу до
  `x-codex-primary-reset-at` (`codex.rs:838-870`).
- 429 кулдаунит аккаунт на `Retry-After` (без него 60 с), 402/403 — 15 минут,
  401 после refresh — 15 минут плюс `needs_relogin`.
- Остаток квоты **не** участвует в выборе: он только стоп-сигнал. Поэтому
  «аккаунт с большим остатком мало использован» — это нормальная работа
  QuotaFailover, а не дефект.

Разбор конкретного случая: chatgpt-5 простоял в карантине по 401-refresh с 01:59
до 17:43, затем за 21 минуту отдал 74 вызова и попал под soft-stop 95→96 % с
reset в 01:51:50 12.12; ни одного 429 у него не было.

## 5. Что осталось доделать

1. **Кнопка отмены входа.** Backend умеет
   `POST /api/connections/oauth/codex/{login_id}/cancel`, в UI её нет. Pending
   живёт 15 минут (`LOGIN_TTL_SECS`, `codex_login.rs:28`) и блокирует новые входы
   ответом 409 «another Codex login is already pending». Это главный незакрытый
   дефект: после неудачной попытки оператор ждёт 15 минут.
2. **Тесты GPUI** — довести `cargo test --manifest-path desktop/gpui/Cargo.toml`.
3. **Визуальная проверка** кнопки в запущенном приложении
   (`desktop/gpui/tools/screenshot.sh launch` → `shot providers` → `stop`).
4. **Ошибки 409/503** в UI сейчас показываются общим текстом; стоит проверить,
   что сообщения «login already pending» и «Codex login is not configured» читаемы.
5. **Имя аккаунта**: UI отправляет `name: ""`, шлюз подставляет email
   (`codex_login.rs:660-668`). Решить, нужно ли поле имени в форме.
6. **Приоритет**: у всех десяти аккаунтов `priority = 10`, управлять порядком
   из UI нельзя. Если порядок нужен оператору — отдельная задача.

## 6. Что не трогать

В дереве лежит отдельный незакоммиченный фикс лимита контекста
(`model_spec.rs`, `context_pruner.rs`, `routing.rs`) и связанные с ним правки
`db`/`usage`/`admin`. Он не относится к этой работе и по указанию владельца должен
уйти отдельным коммитом: не включать его в коммит Codex-части и не откатывать.

Правка этой работы — только `desktop/gpui/src/views/providers.rs`.

## 7. Быстрые проверки

```sh
curl -s http://127.0.0.1:20128/healthz
sqlite3 ~/.heterion-router/storage.sqlite "select name, priority, is_active from provider_connections where provider='codex' order by created_at desc;"
sqlite3 ~/.heterion-router/storage.sqlite "select value from key_value where namespace='codex' and key='active_connection';"
grep -E 'backend available: codex|codex account' ~/.heterion-router/gateway.log.2026-12-11 | tail
```
