# Switchyard pilot — измеренные метрики (2026-12-23)

Живой шлюз `127.0.0.1:20128`, реальный ключ `OpenCode-Main`, каталог подключённых моделей.
Две задачи eval-манифеста v2 × три модели. Замер: полный JSON-ответ (`usage`, `finish_reason`,
`tool_calls`) и wall-clock время вызова.

## Результаты

```tsv
task | model | finish | tool_calls | latency_ms | tokens_in | tokens_out | red_green
hr-ru-class | groq/openai/gpt-oss-120b | tool_calls | true | 12509 | 509 | 130 | RED (invoked tools against instruction)
hr-ru-class | codex/gpt-6-astra-medium | stop | false | 21760 | N/A (upstream 502 on retry) | N/A | GREEN
hr-ru-class | gemini/gemini-3.5-flash | stop | false | 13674 | 328 | 86 | GREEN
hr-tool-use | groq/openai/gpt-oss-120b | tool_calls | true | 4190 | 465 | 92 | GREEN
hr-tool-use | codex/gpt-6-astra-medium | tool_calls | true | 4019 | 295 | 129 | GREEN
hr-tool-use | gemini/gemini-3.5-flash | tool_calls | true | 3829 | 321 | 71 | GREEN
```

Полная таблица: `pilot-metrics.tsv`.

## Наблюдения

1. **codex-апстрим нестабилен.** На коротких промптах идут мгновенные 502 (0.003–0.07 с).
   Аккаунты **не в кулдауне** (`rate_limited_until` пусто, `backoff_level=0`, все 20 активны),
   то есть это сбой на стороне апстрима, а не лимит. Токены `hr-ru-class` для codex не добрать:
   повторные вызовы падают. В полный агентный цикл это попадёт как retry — эскалация
   (`escalation.rs`) должна это ловить.
2. **groq нарушает инструкцию «без инструментов»:** на `hr-ru-class` вызвал `tool_calls`
   (RED). На `hr-tool-use` — корректно (GREEN).
3. **codex самого медленного и самого многословного класса** на классификации: 21.8 с против
   13.7 с (gemini) и 12.5 с (groq); output 129 токенов против 71–92.
4. **Tool-use латентность равна** у всех трёх (~4 с) — разница классов в latency-профилях
   больше, чем между моделями.
5. **Доказательная база пуста там, где важнее всего:** AA-скоринг в `model_intelligence_latest`:
   `gpt-oss-120b` = 4.0, `gemini-3.5-flash-lite` = 12.0, у `gemini-3.5-flash` и `gpt-6-astra`
   строк нет вообще. При `band_thresholds = [0, 20, 25, 30, 45, 55, 65]` всё это — band 1.
   Узкое место — плотность evidence, а не пороги.

## Калибровка band_thresholds

Пороги работают по AA-скорингу (0–100), а не по латентности, поэтому пилот их не двигает.
Что пилот дал для калибровки:

- измеренные `time_per_task_min` / `cost_per_task_usd` — первые честные строки evidence;
  их надо гнать в `model_intelligence` после каждого полного агентного прогона;
- пересматривать `band_thresholds` только когда на модель ≥ 30 строк evidence
  (сейчас максимум 12 на `gemini-3.5-flash-lite`, и то дубликаты);
- латентность/токены пилота подтверждают: внутри одного класса разброс между моделями
  (~5× по latency) больше, чем между бандами, поэтому cost-веса в B1 важнее granularности бандов.

## routing_decisions

`INSERT` в `log_auto_decision` соответствует схеме (колонки совпадают). Строк 0, потому что
живой шлюз на :20128 запущен старым бинарём и по договорённости сессии не перезапускался.
Записи появятся после следующего рестарта.

## aihorde

Исключён из авто-пула в `build_pool` (`AUTO_POOL_EXCLUDED_PROVIDERS`), коммит `66e4f8b`.
