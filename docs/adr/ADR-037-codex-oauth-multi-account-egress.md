# ADR-037 — Codex OAuth: пул аккаунтов, последовательная ротация и прокси на аккаунт

- **Статус:** принято 2026-12-11, P0 реализован
- **Связан с:** ADR-022 (обрезанный ответ — length), ADR-033 (стабильность
  разговора), AGENTS.md (429 — квота, 4xx не роняет breaker)

## Контекст

Протокол входа ChatGPT/Codex измерен в трёх независимых клиентах (Pi Desktop,
MiniMax Code, Codex CLI 0.174.0-alpha.17): PKCE S256, loopback
http://localhost:1455/auth/callback (fallback 1457), device-code
/api/accounts/deviceauth/*, refresh через /oauth/token, запрос к
https://chatgpt.com/backend-api/codex/responses с chatgpt-account-id,
originator и OpenAI-Beta: responses=experimental.

В реестре codex уже был (registry.json:2084, format openai-responses, executor
codex, auth_type oauth), но исполнителя не было: строка попадала в
generic-ветку openai-responses, которая не обновляет токен, не шлёт
chatgpt-account-id и не умеет прокси. Ни Pi, ни MiniMax Code, ни Codex CLI не
поддерживают мультиаккаунт с прокси на аккаунт (у всех один credential и
глобальный env-прокси).

Владелец (2026-12-11): аккаунты платные и используются в пределах своей квоты;
пул нужен, чтобы не выполнять вход/выход вручную. Это распределение нагрузки
между подписками, а не превышение лимитов.

## Решение

1. **Один аккаунт = одна строка provider_connections** (provider codex,
   auth_type oauth, id codex-hex). Повторный логин идемпотентен: строка ищется
   по provider_specific_data.account_id, токены обновляются, id сохраняется.
   Токены, refresh и proxy_url шифруются FieldCrypto (enc:v1:, STATIC_SALT не
   менялся); без ключа шифрования логин отвечает 503 и ничего не пишет.

2. **Отдельный исполнитель codex** регистрируется в main.rs до generic-ветки
   openai-responses; URL берётся из реестра как есть
   (/backend-api/codex/responses), resolve_responses_url к нему не применяется.

3. **Ротация последовательная** (quota_failover, по умолчанию): активный аккаунт
   обслуживает все запросы, пока у него есть квота; после 429 (или
   x-codex-primary-used-percent >= 95) курсор переходит к следующему eligible по
   priority DESC, id ASC. После reset аккаунт снова eligible, но текущий не
   вытесняет. round_robin — явная опция (HETERION_ROUTER_CODEX_ROTATION).
   Параллельного использования двух аккаунтов нет. Один запрос пробует не более
   трёх аккаунтов — retry storm запрещён.

   **Ротация липкая между рестартами.** Аккаунт, который обслужил последний
   запрос, пишется в key_value (namespace codex, key active_connection) и при
   старте засевает курсор: первый запрос после рестарта идёт к нему, а не к
   первой строке в priority DESC, id ASC. Кулдауны и needs_relogin остаются в
   памяти исполнителя и рестартом сбрасываются — восстанавливается только
   выбор аккаунта.

4. **Отказы.** 401 — один refresh под per-account lock и повтор того же запроса;
   invalid_grant / refresh без токена — needs_relogin в памяти, строка в БД
   остаётся; 429 — кулдаун аккаунта из Retry-After (или 60 с); 402/403 — 15
   минут; 5xx/transport — поверх, breaker решает routing; ошибка egress —
   502 egress_unavailable, breaker не трогается.

5. **Прокси на аккаунт — fail closed.** proxy_url хранится зашифрованным,
   reqwest::Proxy::all (системный/env-прокси не подмешивается), socks5://
   нормализуется в socks5h:// (DNS на стороне прокси), пул соединений ограничен.
   Ошибка прокси не фолбэкается на прямой egress: следующий аккаунт идёт через
   свой прокси, а аккаунт без прокси не попадает в пул при
   HETERION_ROUTER_CODEX_REQUIRE_PROXY=1. Нечитаемый proxy_url — аккаунт
   пропускается.

6. **Тело и заголовки.** openai_to_responses + принудительно store:false,
   include:["reasoning.encrypted_content"]; клиентский complete всегда уходит
   потоком и склеивается обратно — на stream:false upstream отвечает 400
   Stream must be set to true (живой замер 11.12.2026);
   session-id/prompt_cache_key — sha256 стабильного префикса разговора
   (sticky::conversation_key), а не случайный id на запрос. originator/UA — один
   стабильный на пул (env), без подделки отпечатка.

7. **Admin API.** POST /api/connections/oauth/codex/start (browser|device_code,
   proxy_url), GET .../login_id, POST .../login_id/cancel; PATCH
   /api/connections/id принимает proxy_url/clear_proxy/proxy_enabled; GET
   /api/connections отдаёт только маскированный proxy {scheme, host, port,
   has_auth}. Один pending логин на процесс, 15 минут, callback только loopback
   + проверка state. Новый аккаунт требует рестарта (restart_required: true) —
   бэкенды строятся на старте.

8. **Наблюдаемость.** Логи: connection id, model, status, retry-after, proxy
   host (без userinfo), x-codex-* проценты; токены/коды/URL с userinfo не
   попадают ни в логи, ни в API. Сдвиг часов больше 60 с по Date — WARN
   (log-only).

## Границы: что сознательно не реализовано

Geo-подбор прокси (совпадение страны egress с регионом аккаунта), оценка
репутации/балла прокси (включая прогоны CamouFox и чекеры), закупка и парсинг
списков резидентских прокси, Tailscale/SOCKS5-выходы для смены страны, подмена
timezone/locale/DNS, JA3/JA4 и header-order spoofing, cookie/session transplant,
создание аккаунтов. Это evasion, а не hardening: оно противоречит ToS провайдера
и позиции проекта
(docs/references/omniroute/docs/security/STEALTH_GUIDE.md:17). Прокси здесь —
стабильный сетевой egress на аккаунт, не anti-detection.

Ответственность за соответствие ToS и за то, в каком регионе допустимо
использовать аккаунт, несёт оператор. Шлюз не проверяет регион и не гарантирует
отсутствие блокировки.

## Следствия и ограничения

- Prompt cache живёт, пока активен один аккаунт; переход по исчерпанию его
  теряет (affinity — возможное продолжение).
- Browser-логин идёт сетью браузера; token exchange — через прокси аккаунта.
- Discovery каталога (WS-G) реализован: GET /backend-api/codex/models с
  client_version=0.200.0 идёт клиентом аккаунта (через его прокси), с
  заголовками chatgpt-account-id (из access-JWT) и originator; ответ
  разбирается по slug, visibility=list и context_window/max_context_window.
  Пустой или ошибочный ответ не стирает прежний каталог (ADR-034). Квота для
  codex пробным запросом не измеряется: это стоило бы той самой квоты, поэтому
  исполнитель отслеживает x-codex-* в памяти, а measurement — listing-only.
- Preflight отдельным probe не делается: первый запрос аккаунта и есть проверка,
  а его ошибка переводит аккаунт в proxy_down.
- Clock skew проверяется наблюдением (WARN), а не блокировкой пула.

## Тесты

codex.rs: claim chatgpt_account_id, PKCE/authorize URL, store:false и заголовки,
стабильность session-key, последовательная ротация A→B, самый длинный Retry-After
при исчерпании пула, invalid_grant выключает только свой аккаунт, мёртвый прокси
уводит на следующий аккаунт. codex_login.rs: занятый callback-порт и проверка
state. heterion-router-http: CONNECT-прокси, недоступный прокси — Egress,
socks5h-нормализация. heterion-router-db: proxy_url в round-trip/patch и
boot-миграция. credentials.rs: расшифровка прокси и account_id, нечитаемый прокси
пропускает аккаунт. provider_catalog.rs: кодекс-каталог читается через
заголовки аккаунта (slug/visibility/context) и пустой ответ не стирает
сохранённый каталог. tests/codex_oauth.rs: ротация через RoutingBackend,
мёртвый прокси не открывает breaker при пороге 1, исчерпание пула даёт
модельный кулдаун (не провайдерный).
