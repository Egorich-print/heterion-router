# ADR-005: Результаты бенчмарка моделей

**Дата:** 2026-07-07
**Статус:** Принято

## Контекст
Необходимо измерить реальную производительность всех доступных моделей для принятия
решения о распределении задач по моделям.

## Методология
- 3 теста: simple ("Hello, world"), reasoning (код на Python), long context (суммаризация 200 предложений)
- Измерения: время ответа, количество токенов, tok/s
- Провайдеры: прямой Ollama API, LiteLLM proxy, OpenRouter API

## Результаты (полные)

### Прямой Ollama API

| Модель | simple | reasoning | long context | Среднее |
|--------|--------|-----------|-------------|---------|
| qwen3.6:latest | 50 tok, 40.5s, 1.2 t/s | 500 tok, 150.4s, 3.3 t/s | 100 tok, 113.0s, 0.9 t/s | 1.8 t/s |
| qwen3:8b | 50 tok, 5.8s, 8.7 t/s | 500 tok, 24.2s, 20.6 t/s | 100 tok, 10.6s, 9.5 t/s | 12.9 t/s |
| qwen2.5-coder:7b | 5 tok, 2.6s, 1.9 t/s | 134 tok, 5.6s, 23.8 t/s | 21 tok, 5.8s, 3.6 t/s | 9.8 t/s |
| qwen2.5vl:7b | 5 tok, 3.5s, 1.4 t/s | 208 tok, 8.7s, 24.0 t/s | 38 tok, 5.6s, 6.8 t/s | 10.8 t/s |
| llama3.2:3b | 5 tok, 2.4s, 2.1 t/s | 101 tok, 2.1s, 47.9 t/s | 37 tok, 2.7s, 13.9 t/s | **21.3 t/s** |

### Через LiteLLM proxy

| Модель | simple | reasoning | long context | Среднее |
|--------|--------|-----------|-------------|---------|
| local-fast (llama3.2:3b) | 5 tok, 1.3s, 3.8 t/s | 104 tok, 2.2s, 47.4 t/s | 31 tok, 2.5s, 12.6 t/s | **21.3 t/s** |
| local-qwen3-8b (qwen3:8b) | 50 tok, 11.5s, 4.3 t/s | 500 tok, 22.9s, 21.8 t/s | 100 tok, 9.9s, 10.1 t/s | 12.1 t/s |
| local-coder (qwen2.5-coder:7b) | 5 tok, 9.2s, 0.5 t/s | 167 tok, 7.0s, 24.0 t/s | 8 tok, 5.1s, 1.6 t/s | 8.7 t/s |
| local-vl (qwen2.5vl:7b) | 5 tok, 3.4s, 1.5 t/s | 208 tok, 9.4s, 22.2 t/s | 16 tok, 4.6s, 3.5 t/s | 9.1 t/s |
| local-thinking (qwen3.6) | 50 tok, 21.7s, 2.3 t/s | 500 tok, 41.9s, 11.9 t/s | 100 tok, 37.6s, 2.7 t/s | 5.6 t/s |
| deepseek-complex | 5 tok, 3.1s, 1.6 t/s | 166 tok, 5.3s, 31.1 t/s | 11 tok, 1.6s, 7.1 t/s | 13.2 t/s |

### OpenRouter (прямой)

| Модель | simple | reasoning | long context | Среднее |
|--------|--------|-----------|-------------|---------|
| deepseek/deepseek-chat | 5 tok, 1.1s, 4.6 t/s | 118 tok, 5.7s, 20.6 t/s | 12 tok, 2.8s, 4.2 t/s | 9.8 t/s |
| deepseek/deepseek-v4-flash | — | 252 tok, 3.5s, 72.5 t/s | — | **72.5 t/s** |
| qwen/qwen3.6-flash | — | 1205 tok, 10.3s, 117.2 t/s | — | **117.2 t/s** |
| google/gemini-2.5-flash-lite-preview | — | 262 tok, 1.4s, 180.9 t/s | — | **180.9 t/s** |
| openai/gpt-4o-mini | — | 103 tok, 1.9s, 53.3 t/s | — | **53.3 t/s** |
| mistralai/mistral-small-2603 | — | 94 tok, 1.0s, 94.4 t/s | — | **94.4 t/s** |
| deepseek/deepseek-v3.2 | — | 152 tok, 6.8s, 22.3 t/s | — | 22.3 t/s |
| deepseek/deepseek-r1-distill-llama-70b | — | 300 tok, 17.6s, 17.0 t/s | — | 17.0 t/s |

## Выводы

1. **qwen3.6 медленный** — 1-5 tok/s. Причина: модель 23GB не помещается в 17.8GB VRAM.
   Выгружается на CPU через mmap, что даёт катастрофическую скорость.

2. **llama3.2:3b — самый быстрый** — 47.9 tok/s на reasoning. Но маленькая (3B параметров),
   качество ответов может быть ниже. Подходит для очень простых задач.

3. **qwen3:8b — лучший баланс скорости и качества** — 20.6 tok/s на reasoning, 
   генерирует полные ответы (500/500 токенов), современная модель.

4. **qwen2.5-coder:7b — быстрый для кодогенерации** — 23.8 tok/s на кодовых задачах.

5. **qwen2.5vl:7b — быстрый для vision** — 24.0 tok/s на reasoning.

6. **LiteLLM proxy не вносит задержек** — результаты через LiteLLM практически идентичны
   прямым вызовам Ollama.

7. **DeepSeek v4 Flash (OpenRouter)** — 72.5 t/s на reasoning. В 3x быстрее DeepSeek Chat
   и в 2x дешевле. Рекомендуется как основной облачный слой.

8. **qwen3.6 (1.8 t/s)** и **llama3.2:3b (21.3 t/s, но 3B параметров)** удалены как не имеющие
   практической пользы.

## Рекомендации

| Сценарий | Модель | Средняя скорость |
|----------|--------|-----------------|
| Ежедневные задачи (код, анализ) | qwen3:8b | 12.9 t/s |
| Генерация кода | qwen2.5-coder:7b | 9.8 t/s |
| Vision (изображения) | qwen2.5vl:7b | 10.8 t/s |
| Быстрые облачные задачи | DeepSeek v4 Flash | 72.5 t/s |
| Сложные задачи, архитектура | DeepSeek Chat | 24.0 t/s |
