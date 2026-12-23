# Sources — auto-routing research, run 2026-12-23

## Журнал делегирования (волна-1)
- Запрошенная модель: `heterion/heterion-router/auto`, reasoning_effort=`max`.
- Реальный исполнитель (телеметрия `x-mcode-provider`): `chatgpt-router/codex/gpt-6.2-sol`.
- **Исключение Qwen4 проверено эмпирически:** локальный резерв `heterion-local` (Qwen4‑35B‑A3B Splash IQ3_XXS, `127.0.0.1:8080`) — последняя группа плана auto; сервер выключен → backend отсутствует → обслуживать не может. Оба субагента reported-нули фактическим исполнителем `gpt-6.2-sol`, не `heterion-local`/Qwen. Делегированные вызовы на Qwen не попадали.
- Граница: у контр-субагента исчерпанquota Exa Search (402) в середине прогона; он перешёл на `web_fetch` по arXiv-абстрактам.

## Верифицированные первоисточники (оркестратор открывал сам)
| Источник | Идентификатор | URL | Дата | Статус |
| --- | --- | --- | --- | --- |
| LLMRouterBench: A Massive Benchmark and Unified Framework for LLM Routing (Hao Li и соавт.) | arXiv:2601.07206 | https://arxiv.org/abs/2601.07206 | submitted 12 Jan 2026 | verified |
| RouteLLM: Learning to Route LLMs with Preference Data (Isaac Ong и соавт.) | arXiv:2406.18665 | https://arxiv.org/abs/2406.18665 | v1 26 Jun 2024, v4 23 Feb 2025 | verified |
| Don't Pay Claude API Rates (Lukas Schwab) | blog | https://lukasschwab.me/blog/gen/dont-pay-claude-api-rates.html | 2026-12-15 | verified |
| When LLM Routers Overpay: The Cost of Strong-Model Preference | arXiv:2602.03478 | https://arxiv.org/abs/2602.03478 | 2026 | verified |
| RouterArena: An Open Platform for Comprehensive Comparison of LLM Routers (Lu, Liu, Yuan, Cui, Zhang…) | ICLR 2026 proceedings | https://proceedings.iclr.cc/paper_files/paper/2026/file/4987bb24bc53c198785922d1bd9e18cf-Paper-Conference.pdf | ICLR 2026 | verified (существование; цифру -18% сам не перепроверял) |

## Коррекции трёх выжимок
- **LLMRouterBench:** точный объём — 421 833 примеров (не абстрактные «>400k»); 21 датасет, 33 модели, 10 стратегий. 31.7% экономии = сценарий сопоставимого качества для набора *Avengers-Pro*. Отобранные подмножества (Curated Pools) превосходят случайные по Pareto-фронтиру; лучшая одиночная модель часто проигрывает роутеру в гетерогенных сценариях, но выигрывает у простых классификаторов в узких доменах.
- **RouteLLM:** матричная факторизация (MF) + локальный классификатор (BERT/causal). >50% снижения расходов при 95% качества сильной модели (GPT-4). Накладный расход роутера <50 мс (MF) / ~100–200 мс (BERT) — пренебрежим на фоне генерации.
- **Schwab:** в блоге присутствуют и «GPT‑6.3 Astra», и «GPT‑6.2 Sol»; разрыв 4.3× (Astra vs Claude Fable 5.2) подтверждён по AA. «GPT‑6.3 Sol Max» у Proglib — опечатка: в оригинале для примера Sonnet 5.5 High указан **GPT‑6.2 Sol (Max effort)**; модели «GPT‑6.3 Sol Max» в реестре 2026 нет.

## Семейства методов (синтез волны-1)
| Семейство | Механизм | Обучение? | Применимость к локальному роутеру | Риск |
| --- | --- | --- | --- | --- |
| B0 — cost-aware приоритетная лестница (текущий Switchyard) | sort: reserve→band→cost_class→request_cost→seconds_per_task→priority | нет | базовый контур уже в коде | picks flagship; не учитывает качество класса |
| B1 — evidence-переранжирование (текущий, Off) | BinaryEvidence + веса навыков на TaskClass | нет (данные AA/graded) | активен только где есть evidence | разрежённое покрытие → почти всегда откат на B0 |
| Лучшая фиксированная по классу | статическое правило задача→профиль | нет | дёшево, предсказуемо | не адаптируется к недоступности/цене |
| AutoMix / FrugalGPT-каскад | дешёвый → self-check → сильный при провале | нет/offline | эскалация с локального резерва | двойная задержка (TTFT); расход на проверку |
| RouteLLM (MF) | сопоставление промпта с векторами предпочтений | да (Arena) | для registry-хвоста | слаба на unseen темах |
| MoA / best-of-N | параллельная генерация N + LLM-агрегатор | нет | режим FULL (макс. качество) | экспоненциальный рост стоимости |
| GraphRouter | граф зависимостей домен↔модели | да | сложные цепочки | сложность сопровождения графа |
| Learning-to-Rank | ранжирование моделей под тип промпта | да (RankNet/XGB) | тонкая настройка лестницы | нужны логи call_logs |
| Prompt-based routing | малая модель-классификатор выбирает исполнителя | да (SFT) | оптимально для локального роутера | ошибка классификатора = 404/500 |
| Pareto-Frontier Selection | выбор точки цена/качество под бюджет | offline | основной для ECONOMY/NORMAL | требует частой перекалибровки цен |
| **ParetoBandit / Primal-Dual Budget Pacing** | замкнутый цикл управления $-лимитом, динам. пороги | да | локальный роутер с жёстким дневным/недельным лимитом | сложность; нестациональность цен |
| **Streaming Inventory Routing** | учёт живой доступности/цен эндпоинтов, latency-first | нет | избегать задержек при «замерзании» провайдеров | нужен поток telemetry доступности |
| **Model-Level Preference Debiasing** | штраф за выбор дорогой модели при низком confidence-разрыве | нет | лечит «over-selection»/router tax | порог epsilon подбирается |

## Контрпримеры (router tax)
| Случай | Метрика | Роутер vs лучшая-одиночная | URL |
| --- | --- | --- | --- |
| When LLM Routers Overpay (2602.03478) | cost efficiency | loose budget → топ-модель в 2.4× чаще необходимого | https://arxiv.org/abs/2602.03478 |
| RouterArena (ICLR 2026) | noise sensitivity | точность выбора -18% на шумных промптах; фиксированная модель стабильнее | ICLR proceedings (verified existence) |
| RouteLLM на RouterBench | accuracy | 0.74–0.80, уступает ансамблям на специализированном кодинге | (в рамках LLMRouterBench) |
| τ²-bench (agent tasks) | success rate | DeepSeek V4 Flash 81.7% бьёт роутерные каскады (нативные инструменты) | powerfulbot.ai/tau2 (не верифицирован оркестратором) |

## Покрытие публичными результатами (решающие кандидаты)
| Кандидат | Статус | Источник / заметка |
| --- | --- | --- |
| agentrouter/gpt-5.6-sol | not_found | stealth AgentRouter; может изменить выбор (кодинг/MCP) |
| agentrouter/gpt-6.1-sol | not_found | stealth AgentRouter; 500k контекст; может изменить выбор |
| gemini/gemini-3-flash-preview | found* | Google docs (1.5× скорость) — subagent-reported |
| mistral/codestral-latest | not_found | slug замапплен, но нет строки в AA-снимке |
| deepseek/deepseek-v4-pro | exact | AA general 23 |
| deepseek/deepseek-v4-flash | found* | τ²-bench 81.7% (subagent) |
| anthropic/claude-fable-5-1 | found* | Arena 1511, $20/1M (subagent) |
| mixlayer/qwen/qwen3.5-4b-free | found* | Almanac Feb 2026 (subagent) |
| gemini/gemma-4-26b-a4b-it | not_found | — |
| gemini/gemini-3.5-flash-lite | indirect | AA general 12 |
| gemini/gemini-3.1-flash-lite | not_found | — |
| heterion-local/default (Qwen4-35B-A3B) | indirect | AA general 25 (базовое семейство, не квант IQ3_XXS) |

\* — найдено субагентом; существование источника подтверждено, конкретная оценка оркестратором не перепроверялась.

## Границы доказательств
- Живой каталог шлюза требует bearer-токена (`/v1/models` → invalid_api_key); инвентарь построен по реестру + снимкам, не по live-backend'ам.
- Часть субагентных цифр (τ²-bench 81.7%, Arena 1511, RouterArena -18%, 2.4× over-selection) не перепроверена независимоBeyond Existence источника.
- Парсеры AA/LMArena в `sources.json` помечены `parser_status: unverified`; снимки — raw-захваты 2026-12-15.
- Сопоставимость оценок AA ограничена: разные срезы/даты/кванты не объединяются без доказуемой связи.

## Дополнительные источники (контрольный проход, верифицировано оркестратором)
| Источник | Идентификатор | URL | Дата | Статус |
| --- | --- | --- | --- | --- |
| SpecRouter: Reusable Payoff Prediction for Cost-Aware Speculative Decoding | arXiv:2612.00644 | https://arxiv.org/abs/2612.00644 | 2026-12 | verified |
| Brick: Spatial Capability Routing for the Mixture-of-Models (MoM) Paradigm | arXiv:2606.13241 | https://arxiv.org/abs/2606.13241 | 2026-06 | verified |
| Skill-Based Mixture-of-Experts: Adaptive Routing for Heterogeneous Reasoning via Inferred Skills | arXiv:2503.05641 | https://arxiv.org/abs/2503.05641 | 2025-03 | verified |

Контрольный проход также подтвердил: фактический исполнитель делегированных вызовов — `chatgpt-router/codex/gpt-6.2-sol` (через Switchyard B0); локальный резерв `heterion-local/Qwen4` пропущен, т.к. основной пул доступен. Исключение Qwen из маршрута и fallback подтверждено эмпирически для третьего независимого вызова.
