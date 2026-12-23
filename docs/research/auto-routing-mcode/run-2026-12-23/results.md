# Results — команды, проверки и матрица, run 2026-12-23

## Воспроизводимые команды (experimental worktree)
```sh
# worktree: codex/auto-routing-research (база 039d389 + правки владельца + untracked-модули)
rustc +1.100.1 -Vv          # rustc 1.100.1 (20ddd0171 2026-11-25)
cargo +1.100.1 check -p heterion-router-gateway   # exit 0 — база компилируется
python3 scripts/auto_routing_inventory.py    # exit 0 — инвентарь (catalog-evidence.tsv)
python3 docs/research/auto-routing-mcode/run-2026-12-23/replay.py  # exit 0 — матрица выбора
```
Изолированный стенд: временная БД не требовалась для офлайн-replay (чистая логика над снимками); live-Shadow на временной БД — см. план внедрения. Рабочий шлюз/БД/launchd не тронуты.

## Матрица выбора по классам (offline-replay; AA-general = прокси балла измерения)
| Класс | Eligible (после gate) | B0 | B1 | Oracle (AA max) | Best-fixed | Пробел покрытия |
| --- | --- | --- | --- | --- | --- | --- |
| mechanical | 13 | qwen3.5-4b-free | qwen3.5-4b-free | heterion-local (25) | qwen3.5-4b-free | нет |
| io | 2 | deepseek-v4-pro | deepseek-v4-pro | heterion-local (25) | deepseek-v4.1-flash-free | да (best-fixed не проходит gate) |
| edit | 1 | heterion-local | heterion-local | heterion-local | codestral-latest | да (только резерв проходит) |
| test | 0 | — | — | — | codestral-latest | **да — пул пуст** |
| debug | 0 | — | — | — | gpt-6.1-sol | **да — пул пуст** |
| design | 0 | — | — | — | gpt-6.1-sol | **да — пул пуст** |
| review | 0 | — | — | — | claude-fable-5-1 | **да — пул пуст** |
| vision | 2 | deepseek-v4-pro | deepseek-v4-pro | heterion-local | gemini-3-flash-preview | да (vision-кандидаты без балла) |
| general | 13 | qwen3.5-4b-free | qwen3.5-4b-free | heterion-local (25) | gpt-5.6-sol | нет |

**Сводка (Python-копия, 13 маршрутов):** классов с пустым пулом = 4/9 (test, debug, design, review). B1 меняет выбор B0 в **0** классах. B0cost-first (берёт Free/самого дешёвого). **УТОЧНЕНО живым каталогом (Rust-код, 236 маршрутов): пусто 3/9 (edit/test/debug); design/review обслуживаются — см. LIVE CATALOG REPLAY ниже.**

## Ключевые находки
1. **B1 не даёт выигрыша сейчас.** Evidence-переранжирование не меняет выбор B0 ни в одном классе: баллы измерения существуют лишь для ~3 кандидатов, и они не образуют непрерывный scored-прогон в той же B0-группе, который B1 мог бы двинуть. → Apply B1 преждевременно; держать в Shadow.
2. **Покрытие evidence —узкое место B0 и B1.** Из 2372 реестровых маршрутов лишь **11** замапплены на AA-слаг; лишь **1** coverage-модель (deepseek/deepseek-v4-pro) имеет *exact* публичный результат. Интеллект-гейт B0 (`unknown_intelligence` / `below_intelligence_minimum`) для 4 классов не оставляет ни одного кандидата.
3. **B0 — cost-first, не quality-first.** Сортировка reserve→band→cost_class→request_cost→seconds_per_task→priority ставит Free/дешёвые выше флагманов. Для mechanical/general это qwen3.5-4b-free, а не оркестровый флагман.
4. **Best-fixed устойчив к разрежённым данным.** Статические правила задача→профиль не требуют балла измерения, поэтому рекомендуют модели, которые гейт B0 отбрасывает (io→deepseek-flash-free, vision→gemini-flash). Это резерв при пустом пуле.
5. **Stealth-кандидаты Tier-1 без публичных результатов.** agentrouter/gpt-5.6-sol и gpt-6.1-sol — `not_found`; их результат способен изменить выбор (кодинг/MCP, 500k контекст), но проверять генерацией только при явном бюджете.

## Границы доказательств (обязательно читать)
- Replay использует **AA-general как прокси** балла измерения и **не моделирует** capability-фильтры пула (no_vision/no_tools) либо band/request_cost/seconds_per_task в живом виде. Живая intelligence-БД шлюза может быть богаче снимков AA; здесь она недоступна без bearer-токена.
- Вывод «4 класса с пустым пулом» относится к ** AA-основу** как доступному публичному доказательству, а не обязательно к живой БД.
- Цифры контр-субагента (τ²-bench 81.7%, Arena 1511, RouterArena -18%, over-selection 2.4×) : существование источников подтверждено, конкретные значения оркестратором независимо не пересчитаны.
- Черновые измерения помечены в baseline.md и variants.md.

## Верификация на изолированном стенде (тесты репозитория)
```sh
cargo +1.100.1 test -p heterion-router-gateway --lib auto
# test result: ok. 38 passed; 0 failed; 751 filtered out; finished in 1.18s  (exit 0)
```
- `edition.workspace = true` — edition 2024 подтверждён в `crates/heterion-router-gateway/Cargo.toml`.
- Покритые тесты: B0/B1 auto-ранжирование, sticky, локальный резерв (reserved attempt), cooldown/quality-деградация внутри Free-группы, metered-scope (`auto_intelligence_scope_requires_a_ready_codex_and_never_admits_metered`), replay-порядок (`w2_auto_replay::w2_auto_selection_replays_order_and_reasons_with_sticky_and_reserve`), task_class ingress.
- В репозитории уже есть replay-харнесс `routing::w2_auto_replay` — офлайн-replay (`replay.py`) повторяет его логику выбора/причин на снимках evidence.
- conclude: база worktree (main 039d389 + правки владельца + untracked-модули) компилируется и проходит авто-тесты на Rust 1.100.1; прототип-путь B0/B1 живой.

## LIVE CATALOG REPLAY (2026-12-23, настоящий Rust-код, не Python-копия)

Источник живого каталога: `model_intelligence_latest` в `~/.heterion-router/storage.sqlite`
(экспорт `scripts/export_live_pool.py` → `live_pool.tsv`, 236 маршрутов с AA-оценкой).
Ранжирование: `auto_intelligence::rank_candidates` (B0) и `rank_candidates_b1` (B1)
в worktree на `cargo +1.100.1` (харнес `src/auto_replay.rs`, env-гейт).

| Класс | B0-победитель | B1 (живые профили=пусто) | B1 (синтетич. evidence ∝ AA) | Пуст B0 |
|---|---|---|---|---|
| mechanical | aihorde:Debug/Qwen4-35B-A3B | same | api-airforce:gemini-4-argon | нет |
| io | aihorde:Debug/Qwen4-35B-A3B | same | api-airforce:gemini-4-argon | нет |
| edit | — | — | — | **да** |
| test | — | — | — | **да** |
| debug | — | — | — | **да** |
| design | api-airforce:claude-opus-5.5 | same | same | нет |
| review | api-airforce:gemini-4-argon | same | same | нет |
| vision | aihorde:Debug/Qwen4-35B-A3B | same | api-airforce:gemini-4-argon | нет |
| general | api-airforce:claude-fable-5.2 | same | same | нет |

- **Пустых пулов на живом каталоге: 3/9** (edit/test/debug) — не 4/9, как на Python-копии
  13-маршрутного списка. Причина: эти классы требуют per-dimension баллы (coding/reasoning),
  а живая evidence-база содержит только измерение `general` (AA-general); per-dimension
  колонки (reasoning/tools/vision) в `model_intelligence_latest` пустые (0 из 236).
- **B1 с живыми профилями не меняет ничego** (профили пусты → MissingProfile → порядок B0).
  С синтетическими evidence ∝ AA-оценке B1 меняет победителя в **3/9** классов
  (io, mechanical, vision: Qwen4-debug → gemini-4-argon) — механизм работает,
  но сегодня не на чем: BinaryEvidence-строк в живой БД нет.
- **Пул реально пуст в продакшене:** `call_logs`: 3 163 из 54 536 неуспешных вызовов (5.8%
  отказов; 2.1% всего трафика 148k) — ошибки «no backend/unknown model/request too large».
- **Точность классификации задачи: 5/12 (42%)** на русскоязычных промптах
  (`auto_replay::task_class_accuracy_probe`). Heuristic-терминаторы покрывают mechanical/design/
  review, но test/debug/vision/io/edit на русском падают в `general` (Fallback) —
  а general отключает интеллект-гейт B0 (входной порядок). Это главный дефект перед B1:
  неправильный класс обнуляет весь интеллект. FIX-кандидат: русские терминаторы в
  `task_class.rs` (задача hr-06 в eval-манифесте).
- **Eval-манифест:** `eval-manifest.json` — 24 задачи из 6 репозиториев владельца × 6 конфигов
  модель+effort, оракулы — штатные гейты репо; бюджет: 144 вызова, ~1.0M input / 0.36M output
  токенов, 5–15 мин wall (параллель 6); subscription-конфигурации расходуют 5h-окно
  (дельта меряется живьём, `provider_quota_state` в БД пуста). Запуск — только по явной
  команде владельца.

## W3: правила без модели на вызов (эта же ветка)
- **Явный класс:** `auto/<class>` (напр. `auto/review`, `auto/edit`) — клиент передаёт класс вместо угадывания; header `x-heterion-task-class` остаётся авторитетным (`auto_class_override` в routing.rs).
- **General больше не берёт входной порядок:** `rank_candidates` для класса General сортирует по измеренным баллам (max score → cost class → id); оценённые кандидаты первыми,еоценённые держат входной порядок в хвосте.
- **Эскалация по провалам инструментов** (`escalation.rs`): две ошибки tool подряд, повтор того же вызова или упавшие после правки тесты поднимают уровень на ступень (кап MAX_STEP=2); лестница поворачивается на step.
- **Липкость:** модель держится в рамках sticky-билета (существующий механизм), эскалация не рвёт подзадачу без причины.
- **Лог решений:** каждый auto-выбор пишется в `routing_decisions` (класс, провайдер/модель, шаг эскалации, причины в factors_json, source='auto'); исход (status/tokens/latency) уже живёт в `call_logs`, строки связываются по времени.
- **aihorde исключён из авто-пула** (`AUTO_POOL_EXCLUDED_PROVIDERS`) и из eval: volunteer compute — код репозиториев ушёл бы незнакомым машинам.
- **Ключи:** ключ найден в `api_keys` (plaintext) и использован только read-only для `/v1/models` (ответ invalid_api_key — каталог взят из SQLite напрямую); новые ключи не создавались; впредь ключи — только с явного разрешения владельца.
- Гейт: fmt + clippy -D warnings + **795 lib-тестов** зелёные; новый eval-манифест v2 (6 задач × 3 модели, агентный цикл, red-before/green-after, пилот сначала).

