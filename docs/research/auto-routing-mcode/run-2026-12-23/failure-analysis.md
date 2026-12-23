# Разбор 54 536 неуспешных вызовов (call_logs, замер 23.12.2026)

Всего трафика ~148 079; отказов 54 536 (**37%**).

## Причины (по error_summary)

| Причина | Кол-во | Доля | Примечание |
|---|---|---|---|
| stream_error (обрыв потока) | 34 972 | 64% | съедает квоту: 323M input-токенов на отказах |
| model_deprecated (410/404 model) | ~11 000 | 20% | cloudflare-ai 4 534, opencode-free 809, llm7 413+ |
| auth_invalid (401) | 5 316 | 10% | kilocode 3 189 (INVALID_TOKEN), llm7 784 (revoked) |
| quota/rate (429/402) | ~11 500 | 21% | openrouter 878+535, cloudflare 4 019, pollinations 1 968, gemini 1 591, aion 1 329 |
| payload_too_large (413) | ~9 300 | 17% | pollinations 8 868, cloudflare 293, groq 167 |
| geo_block | 1 452 | 2.7% | gemini «User location is not supported» |
| route_404 | 1 114 | 2% | command-code «not a registered API route» |
| request_format (400) | ~1 500 | 2.7% | groq 415 (messages format), cloudflare 373 |

(доли пересекаются: категории перекрываются по провайдерам)

## Провайдеры-лидеры отказов
pollinations 11 338 · cloudflare-ai 9 428 · groq 4 284 · gemini 3 810 · kilocode 3 319 · openrouter 2 113 · aion 2 096 · llm7 1 981 · null 1 380 · command-code 1 162 · agentrouter 1 100 · opencode-free 1 081.

## Динамика
Всплеск 15.12 (3 124 отказа) и 11.12 (304); остальные дни 6–141/день. Отказы не Concentrated — фоновый шум плюс две волны.

## Повторы
982 повторных вызова в 165 группах (session_tag+requested_model) — диалоговые ретраи умеренные, массового «повтора одного запроса» нет.

## Расход лимита
Токены тратят лишь **2 642** отказных вызова из 54 536 (5%): 323M input + 129K output. Основные пожиратели: agentrouter 120M, null-провайдер 94M, gemini 7.6M, pollinations 3.8M, openrouter 3.7M. Остальные 95% отказов (deprecated/auth/413/404) квоту НЕ жгут — они отбиваются до генерации.

## Вывод для роутинга
37% отказов — это не выбор модели, а жизненный цикл каталога: устаревшие модели в пуле, протухшие ключи, лимиты payload. Действия:
1. Чистка deprecated/404 маршрутов из пула (cloudflare-ai, opencode-free, llm7, command-code).
2. Ротация ключей kilocode/llm7 (auth_invalid).
3. stream_error — самый дорогой по токенам: нужен resume/повтор с другой модели, а не просто лог.
4. Payload-лимиты: pre-check размера запроса до отправки (pollinations/groq/cloudflare 413).
