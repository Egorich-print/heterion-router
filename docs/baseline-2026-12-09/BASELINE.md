# Baseline 2026-12-09 (R0)

## Срез

- HEAD: `1450a938f232d6335649d0c478a24d1cf2d35d81` («docs: индекс документации, план и справочные материалы»).
- Рабочее дерево **не чистое** и не считается baseline: `M .gitignore`, `M AGENTS.md`,
  неотслеживаемые `docs/PLAN-2026-12-QWEN4-AND-ROTATION-HYGIENE.md`,
  `docs/PLAN-2026-12-QWEN4-AND-ROTATION-HYGIENE-NEXT.md`, `docs/baseline-2026-12-08/`.
  Эти правки не откатывались.
- Toolchain: `rustc 1.99.1 (58cf8f9c3 2026-10-13)`, `cargo 1.99.1 (5f94df478 2026-08-27)`;
  `rust-toolchain.toml` — channel `1.99.1`.
- Исторический gate 2026-12-08: `scripts/ci/check.sh` EXIT=0. Новый gate в этой сессии
  запускается после правок R0; его результат — в конце этого файла.

## Изолированный стенд (R0)

- Только loopback и одноразовый каталог: `HETERION_ROUTER_HOST=127.0.0.1`,
  `HETERION_ROUTER_PORT=20138`, `HETERION_ROUTER_DATA_DIR=<mktemp -d>`,
  `HETERION_ROUTER_REQUIRE_AUTH=1`.
- Апстримы — локальные mock/wiremock-серверы; реальные площадки не вызываются.
- Production `:20128`, sidecar `:20129`, их data dirs и launchd не затрагиваются;
  teardown — только по PID тестового процесса.
- Синтетические ключи и SQLite; никаких секретов из живых конфигов.

## Контракты, которые закрепляет этап

- Порядок: локальный резерв — последняя группа плана Auto, после всех облачных
  кандидатов, независимо от tier и soft cooldown.
- Бюджет: при наличии вызываемого резерва основной пул получает не больше
  `AUTO_MAX_ATTEMPTS - 1` = 23 попыток из 24, резерв — одну; без резерва все 24
  остаются основному пулу. Формула и лимит не меняются.
- Прямые `provider/model` вызовы и явные комбо этим контрактом не затрагиваются.

## Команды

```sh
git rev-parse HEAD
git status --short
rustc --version && cargo --version
cargo test -p heterion-router-gateway --test local_reserve
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
sh scripts/ci/check.sh
```

## Результат gate

- `scripts/ci/check.sh` (fmt + clippy workspace + `cargo test --workspace`):
  **EXIT=0, all green** на дереве R0 (2026-12-09). Полный журнал —
  `/tmp/heterion-r0-gate.log` (вне репозитория).


## Матрица стенда (замер 2026-12-09)

Снято тестом `crates/heterion-router-gateway/tests/stand.rs` (`--nocapture`), один прогон:

- text (`auto`): 200, 1 допустимый кандидат (`stand-free/stand-text`), 7 курируемых
  записей исключены как `no_backend`, latency 2 мс.
- cache-read: upstream прислал `cached_tokens=64`, журнал `call_logs` записал
  `tokens_cache_read=64` с атрибуцией `provider=stand-free`, `model=stand-text`.
- tools (`auto`, объявлена функция): 200; неизвестной модели спецификация по
  умолчанию даёт native tools, поэтому кандидат допущен.
- vision (`auto`, data-URL картинка): не-200; кандидат исключён с причиной
  `no_vision`, upstream не вызван (счётчик запросов не изменился).
- stream (direct `stand-stream/stand-stream`): TTFT 2 мс, первый чанк 220 Б.
- Без ключа: 401; с ключом стенда: 200, upstream видит только токен стенда.
- Порты: слушатель на эфемерном loopback-порту; `:20128`, `:20129` и `:8084`
  не используются, data dir — одноразовый каталог вне продакшена.

Числа latency/TTFT — это замер wiremock-стенда на этой машине, а не прогноз
боевой задержки площадок.

## Прогон R0

- `cargo test -p heterion-router-gateway --test local_reserve`: 3/3 (на прежнем
  коде 2 из 3 падали: резерв стоял не последним и пул не отдавал ему слот).
- `cargo test -p heterion-router-gateway --test stand`: 4/4.
- `cargo clippy -p heterion-router-gateway --all-targets -- -D warnings`: чисто.


## R1 — бесплатные маршруты (2026-12-09)

- ADR-035: Auto допускает маршрут только при действующем доказательстве
  нулевой доплаты; первый срез — `opencode-free` (реестровый `free_only`,
  опубликованные нулевые цены) и `heterion-local` (keyless loopback).
  Неизвестные площадки, включая курируемые, из Auto исключены.
- Механизм: `free_routes::FreeGate` + единая точка в `evaluate_candidate`;
  vision relay (`vision_describers`) проверяется тем же вердиктом; при
  connection-scoped доказательстве смешанный пул исключается целиком.
- Red→green: при отключённом `verdict` все четыре теста падали (unverified
  вызван, relay занял глаза у gemini, истёкшее доказательство диспатчилось,
  mixed pool обслуживался); после включения — 4/4.
- `cargo test -p heterion-router-gateway --test free_routes`: 4/4;
  `--lib free_routes`: 4/4.
- Прямые `provider/model` и явные комбо не гейтятся (проверено тестом relay:
  слепой direct-вызов обслуживается, но не занимает глаза у недопущенной
  модели).
- Полный `scripts/ci/check.sh` (fmt + clippy workspace + `cargo test --workspace`):
  **EXIT=0, all green** на дереве R1 (2026-12-09); журнал
  `/tmp/heterion-r1-gate.log` (вне репозитория).


## R2a — гигиена каталога (2026-12-09)

- ADR-034: измерение и замена разделены; замена идёт одной транзакцией;
  отсутствие — только два подряд свежих непустых авторитетных пропуска;
  `stale_at` ≠ dead; сравнение до `free_only`-фильтра; снимок неизменяем и
  имеет generation; старый замер не перезаписывает новый.
- Схема: `provider_catalog` получает `misses`, `stale_at`, `admitted`,
  `observed_unix` (boot-time convergence, как у остальных добавочных колонок).
- Запись: `record_catalog_observation` (upsert + пропуски + stale в одной
  транзакции), `catalog_snapshot` (только свежие и допущенные); ошибки записи
  каталога и квоты логируются, а не глотаются.
- Роутер: `CatalogState` с неизменяемым снимком и generation; план читает один
  снимок; startup публикует снимок из БД до первого фонового замера; ручной sync
  публикует новый снимок без рестарта.
- Red→green (6 тестов): при возврате прежнего поведения падали 5 из 6
  (нетранзакционная замена теряла историю, misses не росли, старый результат
  переоткрывал маршрут, ручной sync не публиковал); 404-тест зелёный по замыслу.
  После восстановления 6/6.
- Полный `scripts/ci/check.sh`: **EXIT=0, all green** на дереве R2a
  (2026-12-09); журнал `/tmp/heterion-r2a-gate.log` (вне репозитория).


## R2b — координатор измерений (2026-12-09)

- `ProbeSchedule` (виртуальные часы через явный `now_unix`): база 30 мин
  внешние / 15 мин локальные, jitter ±20% детерминированный по ключу,
  TTL свежести 2× базы, backoff после отказов 2→5→10→30 мин, успех
  возвращает базу.
- `SyncCoordinator`: single-flight по `(provider, connection)`, дедупликация
  целей в одном проходе, общий лимит 8 одновременных листингов, окно
  переиспользования 30 с; startup, ручной sync и фоновый цикл идут через один
  экземпляр. Сеть не держит SQLite-lock: цели читаются под коротким guard,
  запись результата — после ответа.
- Фоновый цикл: тик 60 с, измеряет только due-цели, публикует новый снимок
  каталога после прохода. `HETERION_ROUTER_PERIODIC_PROBE` (включён, `0` —
  выключить), `HETERION_ROUTER_PROBE_INTERVAL` — переопределение внешней базы.
- Листинг OpenCode идёт с `x-opencode-session`: фальшивый upstream отвечает
  только при наличии заголовка, иначе 404.
- Red→green: при отключённом single-flight два одновременных вызова делали два
  листинга (тест падал «got 2»); после включения — один.
- Локальный резерв (`heterion-local`, `heterion-qwen4*`) измеряется только
  листингом: chat-проба не отправляется, квота не выдумывается. Red→green:
  с отключённым правилом тест падал на «no quota probe for the local reserve».
- `cargo test -p heterion-router-gateway --test sync_coordinator`: 6/6.
- Полный `scripts/ci/check.sh`: **EXIT=0, all green** на дереве R2b
  (2026-12-09); журнал `/tmp/heterion-r2b-final-gate.log` (вне репозитория).


## R2c — измеренный health и восстановление (2026-12-09)

- `FailureClass`: 401 — credential, 402 — credits, 403 только при упоминании
  баланса/кредитов/оплаты, 404/410 — endpoint; generic 403, 429, 5xx и таймаут —
  transient и в счёт «dead» не идут.
- `ProviderHealth`: 3 подряд однозначных отказа по `(provider, connection)` →
  маршрут dead; один измеренный успех возвращает его. Один мёртвый ключ не
  рушит провайдера: `provider_is_dead` истинно только когда мертвы все
  измеренные ключи; здоровый sibling остаётся. Quota reset сам по себе не
  восстанавливает — только положительный замер.
- Публикация: `live_catalog` убирает мёртвые маршруты из снимка при стартовом
  sync, периодическом цикле и ручном sync; восстановление открывает маршрут
  без рестарта. Health живёт в памяти и перестраивается замером.
- Red→green: с отключённым фильтром мёртвый маршрут оставался в опубликованном
  каталоге (тест падал на «a dead route leaves the published catalogue»).
- `cargo test -p ... --test provider_health`: 3/3; юнит-тесты health: 4/4.
- Полный `scripts/ci/check.sh`: **EXIT=0, all green** на дереве R2c
  (2026-12-09); журнал `/tmp/heterion-r2c-gate.log` (вне репозитория).


## R2d — выселение хвоста и credential-trigger (2026-12-09)

- `first_seen_unix` в `provider_catalog` (insert-only; при конфликте не
  обновляется, кроме нулевого значения) — листинг дату первого наблюдения не
  освежает.
- `catalog_snapshot_evicted`: модель уходит из снимка, если первое наблюдение и
  последний реальный upstream success (`call_logs.status = 200`) старше 7 суток.
  Строка с неизвестным возрастом (0) не выселяется. Курируемые/статические
  записи в таблицу не попадают.
- Флаг `HETERION_ROUTER_CATALOG_EVICTION` (включён; `0`/false выключает
  гигиену, но не no-charge защиту). `live_catalog` применяет флаг и health.
- Credential-trigger: создание/активация подключения запускает фоновое
  измерение только этого подключения и публикацию снимка; `restart_required`
  сохраняется. `invalidate_credential` поднимает generation, и поздний результат
  старого замера не открывает health маршрута.
- Red→green: с выключенным выселением старый хвост оставался в снимке (тест
  падал «left: [fresh, old]»); после включения — 7/7.
- `cargo test -p ... --test catalog_hygiene`: 7/7;
  `--test provider_health`: 4/4 (включая stale credential generation).

- Приёмочные имена R2 закрыты: `catalog_swap_is_atomic_and_rollback_preserves_history`,
  `manual_sync_updates_auto_without_restart`,
  `two_authoritative_misses_only_mark_absent`,
  `live_404_does_not_evict_provider`,
  `three_probe_failures_evict_and_success_restores`,
  `quota_reset_keeps_healthy_sibling`,
  `stale_credential_result_cannot_reopen_route`.
  `provider_health` — 5/5, `catalog_hygiene` — 7/7,
  `sync_coordinator` — 7/7.
- Полный `scripts/ci/check.sh`: **EXIT=0, all green** на финальном дереве R2
  (2026-12-09); журнал `/tmp/heterion-r2-final2-gate.log` (вне репозитория).


## R3 — D4 замер и D1 липкость (2026-12-09)

- D4 на фиксированном каталоге из трёх моделей, 100 уникальных запросов одного
  разговора со стабильным префиксом, без 429/failover:
  - sticky OFF: **3** разные модели, **0** cache-read, 100 вызовов апстрима;
  - sticky ON: **1** модель, **6336** cache-read (99 из 100 — попадание), 100
    вызовов. Дельта положительная, distinct ≤ 3.
  - Замеры — `tests/sticky.rs` (`--ignored --nocapture`), latency стенда ~0 мс.
- ADR-033: идентичность (allowlist заголовка → поле тела → keyed hash
  system+первый user+канонические tools), tenant = api-key id, соль установки
  вне SQLite, LRU 4096 / 30 мин простоя, generation привязки.
- Применение после admission/health/capabilities/спреда; обход только своего
  45-с soft cooldown; локальный резерв не удерживается при доступном основном
  пуле; rebind только по успеху/терминалу SSE; прямой вызов и явное комбо не
  затрагиваются; rotation OFF — прежнее поведение.
- Kill switch `HETERION_ROUTER_STICKY=0`; manage-reset
  `POST /api/router/sticky/reset` (tenant в теле, в лог — только число).
- Тесты: `--test sticky` 6/6 (+2 ignored замера), `--lib sticky` 8/8;
  прямой вызов с привязанным разговором обслуживает названную модель.
- Red→green: с отключённым reorder тест падал «the binding takes the head over
  the spread»; с отключённым rebind — «the success rebound the conversation».

- Полный `scripts/ci/check.sh`: **EXIT=0, all green** на дереве R3
  (2026-12-09); журнал `/tmp/heterion-r3-gate.log` (вне репозитория).


## R4 — NOT RUN (решение владельца, 2026-12-09)

Владелец: «Пока не нужно тестировать Qwen4, это роутер моделей, а не инференс
движок же». Живые A0/A6/A8 не запускались; registry-запись `heterion-qwen4` не
добавлялась, локальный резерв остаётся вне Auto. Синтетический A8-стенд
(`tests/qwen4_stand.rs`, 4/4) остаётся регрессией пути: structured tool call,
image часть доходит, relay не вызван, unloaded-модель видна в листинге, локальный
зонд не шлёт генерацию. Строгий O-1 остаётся BLOCKED. Итоговые O/gates —
`docs/missions/MISSION-2026-12-RESULTS.md`.

- Финальный полный `scripts/ci/check.sh` на дереве миссии: **EXIT=0, all green**
  (2026-12-09), журнал `/tmp/heterion-final-gate.log`.
