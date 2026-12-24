# Долгий прогон Heterion Auto — разбор падения (2026-12-09)

Сессия суб-агента: mvs_d6db115ebb12460086e23dff24c53a8b.
Модель: heterion/heterion-router/auto, effort max; шлюз :20128 (production,
старый бинарь). Задача: независимый аудит миссии 2026-12.

## Что произошло

- Длительность 55,6 минут; 404 сообщения: 2 user, 198 assistant, 204 toolResult;
  204 вызова инструментов, 188 из них run_code.
- **156 вызовов run_code — одна и та же команда** (`cargo test --test sticky --
  --ignored -- --nocapture`) с одним и тем же успешным выводом.
- Контекст к концу: 100 815 prompt-токенов; каждый ход — 1 completion-токен,
  TTFT 4,3–14,9 с, total 7,3–19,5 с.
- Падение 2026-12-09 19:23:56 MSK:
  - pollinations/openai и openai-fast — 413 PAYLOAD_TOO_LARGE: «Prompt too long
    for the free Classic API: 16 000 characters max (about 4 000 tokens),
    counting messages and tools»;
  - kilocode/stealth/glyph-cluster и kilocode/openrouter/free — 401
    INVALID_TOKEN;
  - шлюз: stream upstream error «error decoding response body», клиенту 502
    через 70 с; runtime: BYOK provider custom_provider:heterion upstream error.
- Аудит не завершён: отчёта нет; дерево суб-агент не менял.

## Находки

1. **Цикл на стороне агента** — главная причина. 156 идентичных ходов; ни
   модель, ни runtime не остановились. Ответный repetition guard слеп к
   межходовому повтору tool call.
2. **Нет потолка pollinations в provider_caps.** Free Classic API принимает
   16 000 символов (~4 000 токенов), включая tools; `max_prompt_tokens` знает
   только groq (8 000 токенов), `max_payload_chars` — только oneminai
   (100 000 символов). Промпт 100k был отправлен и отвергнут 413.
   Кандидат на фикс: `max_payload_chars("pollinations") = 16_000` + тест.
3. **Протухший ключ kilocode** — 401 INVALID_TOKEN на двух моделях; ключ
   переавторизовать или отключить подключение.
4. **Обрыв SSE → 502.** После старта потока failover невозможен; клиент
   получает фатальную ошибку.

## Что сделано

- ADR-036 и request-side guard: повтор пары (tool call + одинаковый результат)
  5 раз → 409 `tool_loop_detected` до вызова провайдера. Тесты:
  `--test tool_loop` 3/3, `--lib loop_guard` 4/4; красный прогон на заглушке
  подтверждён (5 повторов уходили в Echo-бэкенд).
- Открыто: потолок pollinations, ключ kilocode, активация guard в production
  (нужен новый бинарь + рестарт; sidecar приложения — после пересборки бандла).
