# Карта документации — heterion-router

> Обновлено: 2026-12-25. Сгенерировано `Tools/project-scaffold.py`.
> Правило: новый документ появляется здесь в тот же день.

## Вход в проект

**План 17.12:** [Heterion Auto — FULL, M1–M10](PLAN-2026-12-AUTO-INTELLIGENCE.md) · [Протокол P0–P2](../.minimax/evals/auto-intelligence-full.md)

| Документ | Заголовок | Размер | Когда читать |
|---|---|---|---|
Дополнительный пакет: [UI-ревью `router-ui-2026-12-14` (`00-START.md`)](router-ui-2026-12-14/00-START.md).

| `AGENT-ROUTER-GUIDE.md` | Heterion Router — краткая шпаргалка для агента | 11 KB | — |
| `INDEX.md` | Карта документации — heterion-router | 12 KB | — |
| `INSTALL.md` | Установка Heterion Router на macOS | 22 KB | — |
| `MCODE-CODEX-POOL.md` | MiniMax Code: пул codex как провайдер и добавление моделей | 10 KB | — |
| `SESSION-2026-12-11-CODEX-OAUTH-POOL.md` | Сессия 2026-12-11: Codex OAuth пул — отчёт и влияние на роутер | 12 KB | — |
| `MISSION-2026-10.md` | MISSION-2026-10 — «Fail-closed & reproducible» | 55 KB | — |
| `PROVIDERS.md` | Провайдеры Heterion Router | 29 KB | — |
| `README.md` | docs/ — индекс | 3 KB | — |
| `ROADMAP-2026-09.md` | Heterion Router — API/CLI Roadmap, сентябрь 2026 | 12 KB | — |
| `ROADMAP-2026-10.md` | ROADMAP-2026-10 — план развития по итогам аудита 2026-10 | 33 KB | — |
| `SWITCHYARD_INTEGRATION_HANDOFF.md` | Switchyard Dynamic Routing Integration — Status & Continuation Guide | 7 KB | — |
| `plan.md` | Аудит состояния — что сделано и что ещё не сделано (2026-11-26) | 11 KB | — |

## adr/

| Документ | Заголовок | Размер | Когда читать |
|---|---|---|---|
| `ADR-001-shared-sqlite-boundary.md` | ADR-001. Граница интеграции JS ↔ Rust — общая схема SQLite | 2 KB | — |
| `ADR-002-gateway-serves-dashboard.md` | ADR-002. Дашборд раздаёт сам шлюз | 2 KB | — |
| `ADR-003-vite-proxy-over-dev-server.md` | ADR-003. Dev-режим UI: Vite-proxy, без второго бэкенда | 1 KB | — |
| `ADR-004-admin-api-mutations.md` | ADR-004. Мутации в admin-API — только то, что шлюз реально обслуживает | 2 KB | — |
| `ADR-005-api-keys-rust-issued.md` | ADR-005. API-ключи выпускаются в Rust в JS-форме | 1 KB | — |
| `ADR-006-supervised-restart-only.md` | ADR-006. Рестарт — только под супервизором | 2 KB | — |
| `ADR-007-desktop-sidecar-shared-bundle.md` | ADR-007. Десктоп — sidecar + тот же бандл | 2 KB | — |
| `ADR-008-rename-to-heterion-router.md` | ADR-008: Переименование в Heterion Router, новый репозиторий (2026-09-19) | 4 KB | — |
| `ADR-009-runtime-security-boundaries.md` | ADR-009: Capability routing, credential rotation и security boundaries (2026-09-25) | 4 KB | — |
| `ADR-010-chathub-upstream-boundary.md` | ADR-010: ChatHub as an upstream provider (2026-09-27) | 3 KB | — |
| `ADR-011-mission-2026-10-scope.md` | ADR-011 — Границы миссии MISSION-2026-10 и «схема ≠ enforcement» | 6 KB | — |
| `ADR-012-rust-199-and-audit-hardening.md` | ADR-012 — Rust 1.99 / edition 2024 и hardening по результатам аудита 2026-10 | 6 KB | — |
| `ADR-013-combo-dead-fields-refactor.md` | ADR-013 — Combo dead fields refactor | 3 KB | — |
| `ADR-014-reasoning-predefinition-opencode-integration.md` | ADR-014 — Reasoning mode predefinition and OpenCode integration | 6 KB | — |
| `ADR-015-combo-active-flag.md` | ADR-015 — Combo active flag for archiving | 4 KB | — |
| `ADR-016-exa-search-integration.md` | ADR-016 — exa-search integration as search tool | 4 KB | — |
| `ADR-017-agentrouter-loop-fix.md` | ADR-017 — Agentrouter loop fix and embeddings handling clarification | 6 KB | — |
| `ADR-018-claude-format-executor.md` | ADR-018 — Claude-format executor for upstream `/v1/messages` providers | 2 KB | — |
| `ADR-019-exa-search-executor.md` | ADR-019 — Exa search executor (`custom`/`exa` providers) | 6 KB | — |
| `ADR-020-claude-wire-tool-calling.md` | ADR-020 — Claude-wire tool calling (request and streaming response) | 3 KB | — |
| `ADR-021-agentrouter-responses-and-client-identity.md` | ADR-021 — agentrouter: Responses-протокол и идентификация клиента | 8 KB | — |
| `ADR-022-truncated-answer-is-length.md` | ADR-022 — обрезанный ответ: `length`, а не `stop` | 4 KB | — |
| `ADR-023-desktop-shell-gpui.md` | ADR-023 — десктоп-оболочка: Tauri v2 → GPUI | 7 KB | — |
| `ADR-024-gpl-license.md` | ADR-024 — лицензия GPL-3.0-or-later для всего дерева | 9 KB | — |
| `ADR-025-web-executors.md` | ADR-025 — веб-исполнители: Rust-шлюз поверх браузерной сессии | 15 KB | — |
| `ADR-026-free-only-mode-and-cloudflare-ai.md` | ADR-026 — Режим «только бесплатно» и адрес Cloudflare Workers AI | 7 KB | — |
| `ADR-027-unified-switchyard-pool.md` | ADR-027 — Единый пул Switchyard: `auto` обслуживает весь живой каталог | 7 KB | — |
| `ADR-028-combo-model-ref.md` | ADR-028 — Ссылка на модель в комбо: голый id или полный ref | 4 KB | — |
| `ADR-029-capability-ladder-and-soft-rotation.md` | ADR-029 — Лестница по возможностям модели и мягкая ротация | 13 KB | — |
| `ADR-030-trust-and-failure-demotion.md` | ADR-030 — Доверие к модели и понижение за провал | 7 KB | — |
| `ADR-031-vision-relay.md` | ADR-031 — Vision relay: the router borrows eyes | 5 KB | — |
| `ADR-032-measured-provider-matrix.md` | ADR-032 — Матрица провайдеров: измеренная причина вместо заявления | 6 KB | — |
| `ADR-037-codex-oauth-multi-account-egress.md` | ADR-037 — Codex OAuth: пул аккаунтов, ротация и прокси на аккаунт | 9 KB | — |
| `ADR-038-intelligence-rotation-free-paid.md` | ADR-038 — Intelligence rotation: бесплатные и подписные ступени | 10 KB | — |
| `ADR-039-manual-auto-levels.md` | ADR-039 — Ручная таблица уровней Auto и достоверный журнал выбора | 7 KB | — |
| `README.md` | ADR — Heterion Router (ранее OmniRoute-Rust, см. 008) | 5 KB | — |

## history/

| Документ | Заголовок | Размер | Когда читать |
|---|---|---|---|
| `README.md` | Frozen upstream history | 657 B | — |
| `task-c1-report.md` | Task C1 — History hidrata `memoryHits` (PR-C, Refs #12639) | 3 KB | — |
| `task-c2-report.md` | Task C2 — timeout no recall de memória (PR-C, Fase 3, Refs #12639) | 4 KB | — |
| `task-c3-report.md` | Task C3 — `requirements` no repeat do Conductor + foco na task nova + teste de auth | 8 KB | — |

## port/

| Документ | Заголовок | Размер | Когда читать |
|---|---|---|---|
| `GPUI-API-NOTES.md` | GPUI 0.2.2 — verified API notes | 16 KB | — |
| `GPUI-PORT-SPEC.md` | Heterion Router desktop: Tauri v2 → GPUI port contract | 9 KB | — |

## research/

| Документ | Заголовок | Размер | Когда читать |
|---|---|---|---|
| `AGENTROUTER-FIX-REPORT-2026-10-27.md` | agentrouter: диагностика и починка провайдера | 12 KB | — |
| `AGENTROUTER-LIVE-CHECK-2026-10-28.md` | agentrouter: живая проверка моделей, баланс и зацикленность | 9 KB | — |
| `ANTIGRAVITY-CODEASSIST-PROTOCOL-2026-11-21.md` | Antigravity / Google AI Code (Cloud Code) — protocol notes | 11 KB | — |
| `BEAM-SUBAGENT-REPORT-2026-10-26.md` | Внешние модели как субагенты в Minimax Code: Beam 1.0 через Heterion Router | 23 KB | — |
| `CAMOUFOX-CONTOUR-2026-11-15.md` | Camoufox-контур: отчёт по состоянию на 2026-11-15 | 19 KB | — |
| `CHATHUB-2026-09.md` | ChatHub integration investigation (2026-09-27) | 6 KB | — |
| `CLINE-REAUTH-2026-11-05.md` | Cline: переавторизация. OAuth недоступен, рабочий путь — API-ключ | 8 KB | — |
| `COMBO-REBUILD-2026-11-05.md` | Пересборка комбо auto-subagent: доступность × бенчмарки | 12 KB | — |
| `CROUTON-ALPHA-STEALTH-2026-11-05.md` | Crouton Alpha (stealth): подключение к роутеру и MiniMax Code | 11 KB | — |
| `CROUTON-OPENROUTER-VPN-2026-11-08.md` | Crouton Alpha через OpenRouter: VPN открыл API, но модель режет регион | 11 KB | — |
| `FREE-API-PROVIDERS-RU-2026-11-05.md` | Провайдеры с бесплатной квотой, доступные из России: API-ключи и OAuth-сессии | 16 KB | — |
| `MCODE-PROVIDER-HOT-RELOAD-2026-12-11.md` | MiniMax Code: горячая подгрузка кастомных провайдеров и моделей | 25 KB | — |
| `GEMINI-VISION-FIX-REPORT-2026-10-26.md` | Gemini на free tier: полный каталог, починенное зрение, реальные квоты | 18 KB | — |
| `PROJECT-AUDIT-2026-09.md` | Heterion Router — project audit (2026-09-29) | 11 KB | — |
| `PROJECT-REPORT-2026-11-24.md` | Heterion Router — состояние проекта (2026-11-24) | 33 KB | — |
| `RATE-CLOUD-2026-11-16.md` | Rate Cloud — разбор площадки (2026-11-16) | 6 KB | — |
| `REPETITION-GUARD-REPORT-2026-10-26.md` | Повторяющиеся ответы: диагноз, измерение, сторож в роутере | 25 KB | — |
| `SWARM-MODELS-REPORT-2026-10-26.md` | Swarm внешних моделей: замена Beam, зрение, авто-выбор и учёт токенов | 28 KB | — |
| `SWITCHYARD-LADDER-2026-11-16.md` | Switchyard: лестница capabilities, доверие и ротация — замер 2026-11-16 | 6 KB | — |
| `SWITCHYARD-SWEEP-2026-11-16.md` | Прогон моделей MCode через роутер: напрямую и через `auto` | 4 KB | — |
| `VISION-RELAY-2026-11-16.md` | Vision relay — живой замер (2026-11-16) | 3 KB | — |
| `agent-turn-outcome-2026-11-16.md` | Исход агентского хода: почему прогон «встал без причины» | 13 KB | — |
| `auto-combo-run-2026-11-16.md` | Прогон комбо `auto` под нагрузкой — 16.11.2026 | 6 KB | — |
| `provider-matrix-2026-11-16.md` | Матрица провайдеров — 277 записей реестра | 14 KB | — |

## research/audit-2026-10/

| Документ | Заголовок | Размер | Когда читать |
|---|---|---|---|
| `01-weaknesses.md` | Weakness audit | 38 KB | — |
| `02-omniroute-parity.md` | OmniRoute → heterion-router parity | 60 KB | — |
| `03-futureagi-parity.md` | 03 — Future-AGI parity audit | 83 KB | — |
| `04-duplicates-deadcode.md` | Duplicates & dead code | 38 KB | — |
| `05-inventory-reorg.md` | Inventory & reorganisation audit — heterion-router (2026-10-02) | 57 KB | — |
| `06-rust199-outofscope.md` | 06 — Rust 1.99 / edition-2024 readiness + out-of-scope defect hunt | 35 KB | — |
| `README.md` | Audit 2026-10 — слабые места, паритет, дубликаты, инвентаризация, Rust 1.99 | 4 KB | — |

## research/chathub-evidence/

| Документ | Заголовок | Размер | Когда читать |
|---|---|---|---|
| `ANCILLARY.md` | ChatHub ancillary capture summary | 1 KB | — |
| `ANONYMOUS-SESSION.md` | Fresh anonymous session verification | 1 KB | — |
| `INDEPENDENT-RECON.md` | ChatHub independent sandbox verification | 3 KB | — |
| `README.md` | ChatHub capture evidence | 900 B | — |

## research/mission-2026-10/

| Документ | Заголовок | Размер | Когда читать |
|---|---|---|---|
| `01-mission-sequencing.md` | 01 — Mission Charter: Heterion Router (следующая миссия) | 94 KB | — |
| `02-responses-contract.md` | 02 — Responses Contract: implementation plan | 65 KB | — |
| `03-routing-providers.md` | 03 — Providers, Routing & Observability | 64 KB | — |
| `04-security-retention.md` | 04 — Security & Data-Retention Planning Audit | 78 KB | — |
| `05-desktop-release.md` | 05 — Desktop, service и release: операционный план | 78 KB | — |
| `06-qa-docs.md` | WS-6 — Mission QA & Documentation Workstream | 60 KB | — |
| `README.md` | Evidence: MISSION-2026-10 | 2 KB | — |
| `combo_design_notes_2026-10-14.md` | Combo Design — 2026-10-14 | 8 KB | — |
| `combo_provider_reasoning_plan_2026-10-14.md` | Plan: Heterion-Router Combo / Provider / Reasoning Hardening | 5 KB | — |
| `model_inventory_2026-10-14.md` | Model Inventory — Heterion-Router (2026-10-14) | 9 KB | — |

## Куда писать

- Журнал сессии / handoff → `docs/history/YYYY-MM-DD-<тема>.md`
- Решение → `docs/adr/NNNN-<слаг>.md`
- Текущее состояние → `STATUS.md` (новое сверху)
