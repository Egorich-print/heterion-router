# ADR-002: LiteLLM как единый gateway к моделям

**Дата:** 2026-07-07
**Статус:** Принято

## Решение
Использовать LiteLLM Proxy как промежуточный слой между OpenCode и провайдерами моделей (Ollama, OpenRouter).

## Причина
- Единый endpoint для OpenCode (не зависит от провайдера)
- Fallback: если локальная модель не отвечает → DeepSeek
- Логирование и мониторинг всех запросов в одном месте

## Последствия
- LiteLLM запущен на localhost:4000
- OpenCode использует `litellm/local-default` и `litellm/deepseek-complex`
- Выбор модели — ответственность агента OpenCode, не LiteLLM
- LiteLLM не анализирует содержание запросов
