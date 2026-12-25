# Baseline — auto-routing research, run 2026-12-23

## База и ветка
- Ветка исследования: `codex/auto-routing-research` (worktree /Users/egorich/Documents/Netac-recovery/Projects/heterion-router-auto-routing).
- Базовый коммит main: `039d389` — "feat(catalog): measure every servable provider…".
- Правки владельца (92 файла) перенесены копией; контрольные суммы — `owner-edits.sha256`.
- Тулчейн: обычный `cargo +1.100.1` (rustup `1.100.1-aarch64-apple-darwin`), edition 2024. Проектный пин 1.99.1 не трогаем.

## Механизм выбора сейчас
- **B0** = `auto_intelligence::rank_candidates` — лестница Switchyard: reserve → band → cost_class → request_cost → seconds_per_task → priority → id. Куративная лестница (7 записей) + registry-хвост (priority 50) + локальный резерв последним.
- **B1** = `auto_intelligence::rank_candidates_b1` — Evidence-переранжирование по `BinaryEvidence` (successes/valid/distinct_tasks) c весами навыков на `TaskClass` и порогом качества. Двигает только непрерывные scored-прогоны в одной B0-группе. **Сейчас `Off`** (`AutoSelectionMode::Off` по умолчанию).
- `TaskClass` (9): mechanical, io, edit, test, debug, design, review, vision, general. `TaskDemand` даёт веса навыков (general/coding/agentic) + flags reasoning/tools/vision.

## Исключение Qwen4 (оркестратор) из delegated-маршрута
- Оркестратор: `Qwen4 35B A3B Splash High IQ3_XXS`. В реестре как провайдер `heterion-local` (alias `heterion`), `auth_type: none`, `base_url: http://127.0.0.1:8080/v1`, единственная модель `default`.
- `is_local_reserve_provider` = keyless + loopback → это **локальный резерв**: последняя группа плана auto, «one of the 24 attempts is held for it when it can answer» (R0).
- В curated-лестнице (gemini/agentrouter/mistral) его нет. Локальный сервер 8080 **сейчас выключен** → backend отсутствует → в пул не попадает и Serve не может.
- Вывод: делегированный `heterion-router/auto` не может попасть на Qwen4 ни в основном маршруте, ни в fallback при текущем состоянии. Граница: если поднять llama-server на 8080, резерв станет доступен последним; для жёсткого исключения — `HETERION_ROUTER_AUTO_EXCLUDE_PROVIDERS=heterion-local` (глобальная env-правка, в ране не применялась).
- Публичные данные AA уже содержат базовое семейство `Qwen/Qwen4-35B-A3B` (general 25, через aihorde) — это *indirect* evidence для кванта IQ3_XXS/Splash, не *exact*.

## Evidence-база (снимки 2026-12-15)
- AA leaderboard snapshot: 200 строк (Intelligence Index `general`, evidence_class, confidence, source_url).
- `aliases.json` маппит из реестра лишь 11 route_key → AA slug — **разреленное покрытие** (важное ограничение для B1).
- `sources.json`: парсеры AA/LMArena помечены `parser_status: unverified`; снимки — raw-захваты.
- `tasks.json`: 9 классов с весами навыков. `roster.json`: planning-каталог, `apply_ready: []`.

## Инвентарь (catalog-evidence.tsv)
- Провайдеров в реестре: 275; моделей-маршрутов: 2372.
- Evidence-статус по всем: {"not_found":2121,"indirect":246,"exact":5}.
- Куративная лестница + резерв (6): {"not_found":5,"indirect":1}.
- coverage_required (7): {"not_found":6,"exact":1}.

### Куративная лестница и резерв
- `gemini/gemini-3.1-flash-lite` — not_found
- `gemini/gemini-3-flash-preview` — not_found
- `gemini/gemini-3.5-flash-lite` — indirect (AA: gemini-3.5-flash-lite, general=12)
- `gemini/gemma-4-26b-a4b-it` — not_found
- `heterion-local/default` — not_found
- `mistral/codestral-latest` — not_found

### coverage_required (решающие кандидаты B1)
- `anthropic/claude-fable-5-1` — not_found
- `deepseek/deepseek-v4-pro` — exact (AA: deepseek/deepseek-v4-pro, general=23)
- `deepseek/deepseek-v4-flash` — not_found
- `gemini/gemini-3.1-flash-lite` — not_found
- `mistral/codestral-latest` — not_found
- `mixlayer/qwen/qwen3.5-4b-free` — not_found
- `opencode-free/deepseek-v4.1-flash-free` — not_found

## Границы доказательств
- Живой каталог шлюза требует bearer-токена (`/v1/models` → invalid_api_key для ключей из `api_keys`); зато SQLite-база `storage.sqlite` доступна напрямую — `model_intelligence_latest` даёт 236 живых маршрутов с AA-оценкой (экспорт `scripts/export_live_pool.py`). Инвентарь в `catalog-evidence.tsv` построен по реестру + снимкам; live-снимок — `live_pool.tsv`.
- Сопоставимость оценок AA ограничена: разные срез/даты/кванты не объединяются без доказуемой связи.
- Пустой пул в проде измерен по `call_logs`: 3 163/54 536 отказов (5.8%) — «no backend/unknown model/request too large».
- Классификатор задач: 5/12 на русскоязычных промптах (test/debug/vision/io/edit → general/Fallback); интеллект-гейт B0 при general не работает.
