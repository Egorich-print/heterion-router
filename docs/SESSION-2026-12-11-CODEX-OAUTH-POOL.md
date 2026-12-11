# Сессия 2026-12-11: Codex OAuth пул в Heterion Router

Отчёт о работе одной сессии: исследование, реализация, живой прогон на пяти аккаунтах,
липкая ротация, логи и подключение пула к MiniMax Code. Коммит, в который попал этот
отчёт, содержит и ранее незакоммиченные правки декабрьской миссии (D1 stickiness,
гигиена каталога, tool loop guard, free routes, локальный резерв) — они лежали в дереве
до начала сессии.

## 1. Что сделано

### 1.1 Исследование

- Измерен OAuth-протокол ChatGPT/Codex в трёх клиентах: Pi Desktop, MiniMax Code,
  Codex CLI 0.174.0-alpha.17 (PKCE S256, loopback 1455/1457, device-code, refresh,
  заголовки chatgpt-account-id/originator, тело Responses со store:false).
- Составлен implementation-ready план (артефакт сессии): workstreams WS-A…WS-H,
  тесты, DoD, границы hardening.

### 1.2 Реализация P0

- **HTTP-слой** (heterion-router-http): feature socks; HttpClient::with_proxy с
  Proxy::all и socks5h-нормализацией, пул 30 с / 2 соединения; HttpError::Egress.
  Ошибка egress в шлюзе — GatewayError::Egress, HTTP 502 egress_unavailable,
  breaker не трогается, прямого fallback нет.
- **БД**: колонка proxy_url в provider_connections, boot-миграция
  ensure_provider_connections_columns, поля в ConnectionRow/Summary/MetaPatch,
  proxy_enabled.
- **Credentials**: Credential { proxy_url, account_id }; нечитаемый прокси означает
  «аккаунт пропущен» (fail closed), account_id читается из provider_specific_data.
- **Исполнитель codex** (codex.rs): пул аккаунтов, quota_failover по умолчанию и
  round_robin опцией, refresh под per-account lock с сохранением ротированного
  refresh_token, claim chatgpt_account_id, кулдауны 429/402/403, invalid_grant →
  needs_relogin без удаления строки, store:false, session-id/prompt_cache_key из
  sticky::conversation_key, per-account Semaphore(2), WARN при сдвиге часов,
  egress-aware SSE-pump.
- **Логин** (codex_login.rs): browser-flow (1455→1457, проверка state) и device-code,
  15 минут, один pending на процесс, dedup по account_id, шифрование токенов и
  прокси; admin start/status/cancel, masked proxy в GET /api/connections,
  PATCH proxy_url/clear_proxy/proxy_enabled, отказ api_key для codex,
  restart_required.
- **Проводка**: ветка executor == codex до generic openai-responses, refresh-callback,
  kill switch HETERION_ROUTER_CODEX=0.
- **Документация**: ADR-037, пункт в AGENTS.md, раздел в README.

### 1.3 P1: discovery каталога

- GET /backend-api/codex/models?client_version=0.200.0 через клиент аккаунта (его
  прокси), заголовки chatgpt-account-id и originator; разбор slug/visibility/context.
- Пустой или ошибочный ответ не стирает сохранённый каталог (ADR-034).
- Квота для codex пробным запросом не измеряется: это стоило бы той же квоты;
  measurement — listing-only, исполнитель отслеживает x-codex-* в памяти.

### 1.4 Живой прогон

- Собрана release-сборка, установлена в ~/.local/bin с бэкапом, launchd перезапущен.
- Живой замер: Codex отвергает stream:false (400 "Stream must be set to true").
  Поэтому client complete всегда уходит потоком и склеивается обратно (SSE-агрегатор
  с tool-call дельтами).
- Подключены пять Plus-аккаунтов (метки chatgpt-1…5), токены зашифрованы enc:v1:,
  прокси пока нет. Запросы codex/gpt-6.2-sol и gpt-5.6-sol отвечают 200; атрибуция
  пишется в call_logs/usage_history.

### 1.5 Липкая ротация и логи

- Активный аккаунт сохраняется в key_value (namespace codex, key active_connection)
  после успешного ответа и восстанавливается при старте: рестарт не сбрасывает
  ротацию на первую строку. Проверено подменой значения и живым рестартом.
- Исправлена атрибуция: роутер вырезает свой attribution-токен до вызова исполнителя,
  поэтому исполнитель отдаёт последний обслуженный аккаунт, а не «голову» пула.
- Логи пула: WARN на каждый отказ аккаунта (429/402/403/401 после refresh,
  invalid_grant, egress/proxy_down, soft-stop ≥95 %, отказ апстрима) с account id,
  статусом и retry-after; INFO на refresh, смену активного аккаунта и стики-возобновление;
  DEBUG на квоту и «account answered».

### 1.6 MiniMax Code

- Custom-провайдер chatgpt-router (baseURL http://127.0.0.1:20128/v1, ключ как у
  heterion) с восемью моделями codex/*, контекстами 500k/272k и уровнями low…max.
- Ultra не объявлен: upstream отвечает 400 invalid_value (поддерживаются none,
  minimal, low, medium, high, xhigh, max); модельные слаги …-ultra тоже 400.
- Правка ~/.minimax/config.yaml подхватывается без перезапуска приложения (pull по
  сигнатуре файла); агент писать в ~/.minimax не может (host guard).
- Документы: docs/MCODE-CODEX-POOL.md (how-to) и
  docs/research/MCODE-PROVIDER-HOT-RELOAD-2026-12-11.md (разбор app.asar).

## 2. Что это меняет для Heterion Router

- **Провайдер codex стал исполняемым.** Registry-запись (executor: codex) больше не
  проваливается в generic openai-responses: у неё свой пул, refresh, account-id,
  прокси и discovery. Модели площадки попадают в каталог через измерение.
- **Новый класс провайдера — OAuth-пул с egress на аккаунт.** Один аккаунт активен до
  исчерпания квоты; переключение по 429/95 %; последний обслуженный восстанавливается
  после рестарта.
- **Ошибки получают новый тип.** Egress — 502 egress_unavailable, не авария
  провайдера: breaker и quality не трогаются, fallback на прямой egress запрещён.
  Контракт «429 — квота, кулдаун модельный» сохранён: наружу 429 уходит только при
  исчерпании пула.
- **Admin-API расширен.** OAuth start/status/cancel, proxy в PATCH, email и
  маскированный proxy в GET /api/connections, запрет api_key для codex.
- **БД.** Аддитивная миграция proxy_url; key_value хранит active_connection.
- **Наблюдаемость.** Структурные логи пула и точная атрибуция запроса к аккаунту.
- **Потребитель.** MiniMax Code теперь может работать через пул как через обычного
  OpenAI-совместимого провайдера, не входя/выходя из аккаунтов вручную.

## 3. Проверки, которые прогонялись

- cargo fmt --all и cargo clippy --workspace --all-targets -- -D warnings — чисто.
- cargo test --workspace — зелёный (на снимке до финальных лог-правок); после них —
  fmt/clippy и 15 codex-тестов lib, все зелёные.
- Новые тесты: 15 в codex.rs (claim, PKCE, store:false, ротация, refresh-retry,
  invalid_grant, egress, стики-возобновление, атрибуция), 2 в codex_login.rs,
  3 в tests/codex_oauth.rs, 11 в tests/provider_catalog.rs (включая discovery и
  «пустой ответ не стирает каталог»), миграция и репозиторий proxy_url.
- Живой стенд :20138 поднимался (health, миграция, admin-guards), затем остановлен;
  живой :20128 обновлён и проверен запросами.

## 4. Что не сделано и что осталось под риском

- Geo-подбор прокси, scoring прокси, резидентские пулы и подмена отпечатка — вне
  scope (ADR-037): это evasion, а не hardening.
- Browser-логин идёт сетью браузера; token exchange — через прокси аккаунта.
- При исчерпании квоты активного аккаунта prompt cache теряется (affinity — P2).
- Кулдауны и needs_relogin живут в памяти: рестарт их сбрасывает (переносится только
  выбор аккаунта); новый аккаунт/прокси требуют рестарта шлюза.
- Оценки лимитов Plus и «качество на токен» по уровням — внешние, не воспроизведены.
- Дашборд для аккаунтов (кнопка вместо curl) — P2.

## 5. Карта изменений

- Код: crates/heterion-router-http/src/client.rs, heterion-router-core/src/error.rs,
  heterion-router-db/{schema_base.sql,migrate.rs,repos.rs},
  heterion-router-gateway/{codex.rs,codex_login.rs,credentials.rs,catalog.rs,
  provider_sync.rs,admin.rs,lib.rs,main.rs,responses.rs,routing.rs}.
- Тесты: gateway/tests/{codex_oauth.rs,provider_catalog.rs,provider_health.rs,
  sync_coordinator.rs,quota_probe.rs,qwen4_stand.rs}.
- Документы: docs/adr/ADR-037-codex-oauth-multi-account-egress.md, AGENTS.md,
  README.md, docs/INDEX.md, docs/MCODE-CODEX-POOL.md,
  docs/research/MCODE-PROVIDER-HOT-RELOAD-2026-12-11.md.

## 6. Как проверить после коммита

```sh
# пул и аккаунты (ключ оператора с manage)
curl -s http://127.0.0.1:20128/api/connections -H "authorization: Bearer $KEY" \
  | jq '.connections[] | select(.provider=="codex") | {name,email,has_proxy,is_active}'

# живой запрос через пул
curl -s http://127.0.0.1:20128/v1/chat/completions -H "authorization: Bearer $KEY" \
  -H 'content-type: application/json' \
  -d '{"model":"codex/gpt-6.2-sol","messages":[{"role":"user","content":"ping"}],"reasoning_effort":"high","max_tokens":64}'

# кто обслужил и кто выпал
sqlite3 ~/.heterion-router/storage.sqlite \
  "select timestamp,model,status,connection_id from call_logs where provider='codex' order by timestamp desc limit 5;"
grep -E 'codex' ~/.heterion-router/gateway.log.$(date -u +%Y-%m-%d) | grep WARN
```
