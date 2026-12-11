# Итог миссии 2026-12: O-1…O-5 и gates R0…R4

- Дата: 2026-12-09. Корень: /Volumes/Netac_SSD/ai-workstation/Projects/heterion-router.
- HEAD 1450a93; рабочее дерево с правками миссии не коммитилось и не пушилось.
- Приёмка: scripts/ci/check.sh (fmt + clippy workspace + cargo test --workspace)
  запускался после каждого этапа и на финальном дереве: EXIT=0, all green
  (журнал /tmp/heterion-final-gate.log). Этапные журналы — /tmp/heterion-r*-gate.log,
  запись — в docs/baseline-2026-12-09/BASELINE.md.
- Решение владельца 2026-12-09: живые замеры Qwen4 пока не нужны — «это роутер
  моделей, а не инференс движок». R4 переведён в NOT RUN; локальный резерв не
  активируется, registry-запись heterion-qwen4 не добавлялась.

## O-критерии

| Критерий | Статус | Доказательство |
| --- | --- | --- |
| O-1: heterion-qwen4 виден с vision/tools, картинка не уходит в relay, usage содержит IMAGE-модальность | **BLOCKED** | Синтетический A8-стенд зелёный (tools structured, image intact, relay 0 вызовов), но нативного счётчика IMAGE у llama-server нет, а живой прогон Qwen4 отложен владельцем. Строгий критерий не подменялся локальной оценкой. |
| O-2: в auto нет моделей без успеха >7 суток и без override; курируемые не меняются | **PASS** | catalog_snapshot_evicted: первое наблюдение и последний call_logs.status=200 старше 7 суток → вне снимка; строка с неизвестным возрастом не выселяется; курируемые/статические записи в таблицу не попадают. Тест the_tail_is_evicted_after_seven_days. |
| O-3: мёртвый провайдер (3 подряд отказа) уходит из auto и возвращается после восстановления | **PASS** | ProviderHealth: 3 однозначных отказа по (provider, connection) → dead; success возвращает; live_catalog убирает мёртвых из публикуемого снимка; периодический цикл публикует восстановление без рестарта. Тесты three_probe_failures_evict_and_success_restores, quota_reset_keeps_healthy_sibling, one_dead_key_does_not_evict_the_provider. |
| O-4: <45 с тот же кандидат, rebind после 429, ≤3 distinct на 100, прирост cache-read | **PASS** | D4: 100 запросов одного разговора, 3 модели — sticky OFF: 3 модели, 0 cache-read; sticky ON: 1 модель, 6336 cache-read. Тесты sticky_survives_soft_cooldown, sticky_rebinds_after_429_in_both_paths, sticky_keeps_tenants_separate, sticky_does_not_bypass_admission_or_capabilities, stateless_keeps_old_seed, a_direct_call_ignores_the_binding. |
| O-5: workspace и scripts/ci/check.sh зелёные; поимённые тесты; красные под #[ignore] | **PASS** | Гейт EXIT=0 после R0, R1, R2, R3; замеры D4 живут под #[ignore] и гоняются отдельной командой. |

## Gates

| Этап | Статус | Ключевое доказательство |
| --- | --- | --- |
| R0 | **PASS** | Изолированный стенд (loopback, in-memory DB, wiremock, 4/4), контракт резерва 23+1 из 24 (red→green 3/3), baseline с SHA/toolchain. |
| R1 | **PASS** | ADR-035, free-only admission; auto_only_calls_verified_free_routes, auto_relay_cannot_call_unverified_route, unknown_or_expired_free_evidence_never_dispatches; mixed pool 0 вызовов; direct/комбо не гейтятся. |
| R2 | **PASS** | ADR-034; 7 приёмочных тестов: атомарная замена, ручной sync без рестарта, два пропуска, 404 не выселяет, 3 отказа + восстановление, quota reset и здоровый sibling, stale credential не открывает маршрут. |
| R3 | **PASS** | ADR-033; D4 OFF/ON (0 → 6336 cache-read); 5 приёмочных тестов липкости + direct-call контракт; kill switch, tenant reset. |
| R4 | **NOT RUN** | Решение владельца: Qwen4 не тестируется, роутер не является инференс-движком. Синтетический A8-стенд 4/4 остаётся регрессией пути (tools, image, relay, unloaded listing, listing-only probe). Живые A0/A6/A8 не запускались. |

## Что не проверено

- Живой Qwen4: максимальный подтверждённый контекст, decode ≥20 tok/s при ≥128K,
  tools ≥90% от облачного контроля, нативные IMAGE-токены. A0/A6/A8 не запускались
  по решению владельца.
- Production :20128 не перезапускался: живой процесс работает на старом бинаре;
  поведение Auto с новыми флагами на живом трафике не наблюдалось.
- Коммит и пуш не выполнялись: запроса на это не было.

## Обратимость

- HETERION_ROUTER_CATALOG_EVICTION (гигиена хвоста), HETERION_ROUTER_PERIODIC_PROBE,
  HETERION_ROUTER_PROBE_INTERVAL, HETERION_ROUTER_STICKY — независимые флаги;
  откат гигиены не выключает no-charge защиту (ADR-035).
- Локальный резерв не активирован: записи heterion-qwen4 в реестре нет, evidence
  для него в ADR-035 отсутствует, поэтому Auto его не выбирает.
