# MiniMax Code: пул codex как провайдер и добавление моделей

Короткий how-to: как подключить пул ChatGPT-аккаунтов роутера к MiniMax Code и как
добавить, изменить или убрать модель. Механика горячей подгрузки и доказательства по
коду приложения — в [research/MCODE-PROVIDER-HOT-RELOAD-2026-12-11.md](research/MCODE-PROVIDER-HOT-RELOAD-2026-12-11.md).

## Схема

```
MiniMax Code (custom provider chatgpt-router)
  -> http://127.0.0.1:20128/v1
  -> пул codex (5 OAuth-аккаунтов, липкая ротация)
  -> ChatGPT (backend-api/codex/responses)
```

Пул ведёт шлюз: один активный аккаунт до 429/95 %, затем следующий; последний
обслуженный запоминается и восстанавливается после рестарта шлюза. MCode видит пул как
одного OpenAI-совместимого провайдера.

## Провайдер в ~/.minimax/config.yaml

Блок кладётся внутрь **custom_provider** рядом с **heterion**, **inkling** и т. д.
**apiKey** — тот же ключ роутера, что стоит у **heterion**.

```yaml
  chatgpt-router:
    kind: custom
    enabled: true
    name: "ChatGPT Router (Codex, 5 accounts)"
    api: openai-completions
    options:
      baseURL: http://127.0.0.1:20128/v1
      apiKey: <тот же ключ, что у heterion>
      authMode: api-key
    models:
      "codex/gpt-6.2-sol":
        name: GPT-6.2-Sol
        enabled: true
        configuration_source: manual
        reasoning: true
        tool_call: true
        attachment: true
        modalities:
          input: [ text, image ]
          output: [ text ]
        limit:
          context: 500000
          output: 32768
        thinking:
          effortOptions: [ low, medium, high, xhigh, max ]
          defaultEffort: high
      "codex/gpt-6.2-astra":
        name: GPT-6.2-Astra
        enabled: true
        configuration_source: manual
        reasoning: true
        tool_call: true
        attachment: true
        modalities:
          input: [ text, image ]
          output: [ text ]
        limit:
          context: 272000
          output: 32768
        thinking:
          effortOptions: [ low, medium, high, xhigh, max ]
          defaultEffort: medium
      "codex/gpt-6.1-terra":
        name: GPT-6.1-Terra
        enabled: true
        configuration_source: manual
        reasoning: true
        tool_call: true
        attachment: true
        modalities:
          input: [ text, image ]
          output: [ text ]
        limit:
          context: 500000
          output: 32768
        thinking:
          effortOptions: [ low, medium, high, xhigh, max ]
          defaultEffort: medium
      "codex/gpt-6.1-sol":
        name: GPT-6.1-Sol
        enabled: true
        configuration_source: manual
        reasoning: true
        tool_call: true
        attachment: true
        modalities:
          input: [ text, image ]
          output: [ text ]
        limit:
          context: 500000
          output: 32768
        thinking:
          effortOptions: [ low, medium, high, xhigh, max ]
          defaultEffort: high
      "codex/gpt-6-astra":
        name: GPT-6-Astra
        enabled: true
        configuration_source: manual
        reasoning: true
        tool_call: true
        attachment: true
        modalities:
          input: [ text, image ]
          output: [ text ]
        limit:
          context: 272000
          output: 32768
        thinking:
          effortOptions: [ low, medium, high, xhigh, max ]
          defaultEffort: medium
      "codex/gpt-6-sol":
        name: GPT-6-Sol
        enabled: true
        configuration_source: manual
        reasoning: true
        tool_call: true
        attachment: true
        modalities:
          input: [ text, image ]
          output: [ text ]
        limit:
          context: 272000
          output: 32768
        thinking:
          effortOptions: [ low, medium, high, xhigh, max ]
          defaultEffort: high
      "codex/gpt-6-luna":
        name: GPT-6-Luna
        enabled: true
        configuration_source: manual
        reasoning: true
        tool_call: true
        attachment: true
        modalities:
          input: [ text, image ]
          output: [ text ]
        limit:
          context: 272000
          output: 32768
        thinking:
          effortOptions: [ low, medium, high, xhigh, max ]
          defaultEffort: high
      "codex/gpt-5.6-luna":
        name: GPT-5.6-Luna
        enabled: true
        configuration_source: manual
        reasoning: true
        tool_call: true
        attachment: true
        modalities:
          input: [ text, image ]
          output: [ text ]
        limit:
          context: 272000
          output: 32768
        thinking:
          effortOptions: [ low, medium, high, xhigh, max ]
          defaultEffort: high
```

Контексты (500k/272k) — из discovery площадки; список моделей и контексты можно
перечитать через шлюз: GET /api/providers/catalog или GET /v1/models.

## Как добавить модель

1. **Возьми slug у площадки.** Он же id после префикса: **codex/<slug>**. Список —
   GET /v1/models (шлюз) или каталог GET /api/providers/catalog; обновить каталог —
   POST /api/providers/sync.
2. **Добавь блок в custom_provider.chatgpt-router.models** по образцу выше. Минимум:
   name, enabled: true, reasoning/tool_call/attachment, modalities, limit.context,
   limit.output, thinking.effortOptions и defaultEffort.
3. **Уровни усиления** — только реально принимаемые: low, medium, high, xhigh, max.
   ultra upstream отвергает (400 invalid_value; поддерживаются none, minimal, low,
   medium, high, xhigh, max); модельные слаги ...-ultra тоже отвечают 400 — не добавляй.
4. **Ключ модели с /** — в кавычках ("codex/gpt-6.2-sol"). Полная ссылка в MCode:
   custom_provider:chatgpt-router/codex/gpt-6.2-sol.
5. **Сохрани атомарно**: сначала бэкап, потом temp-файл в ~/.minimax + mv.
6. **Рестарт не нужен.** Рантайм перечитывает конфиг по сигнатуре файла; открой меню
   выбора модели заново (кэш списка ~5 с). Выбор модели в текущей сессии — отдельное
   действие, не рестарт.

Уровни по умолчанию (рекомендация): Sol — high, Astra/Terra — medium (поднимать на
тупике), Luna — high.

## Ограничения

- **Писать в ~/.minimax агенту нельзя** — это host guard, не Unix-права; sudo его не
  снимает. Файл правит владелец. Агент может подготовить готовый файл, валидировать его
  и отдать одну команду на атомарную замену.
- **Ultra недоступен** (см. выше). Max — верхний рабочий уровень.
- **limit** понимает только context и output; defaultEffort имеет смысл только вместе с
  effortOptions.
- **api** — из списка openai-completions (наш случай), openai-responses,
  anthropic-messages, google-generative-ai.
- **Идентификатор провайдера** не из зарезервированных (minimax, minimax_api, provider,
  custom_provider, openai-codex).

## Горячая подгрузка: что важно знать

- Механизм — **pull по сигнатуре stat** (ino/size/mtime/ctime), не watcher. Конфиг
  перечитывается при каждом обращении, если файл изменился.
- Собственные записи приложения (официальный sync трогает только provider.minimax)
  внешний custom_provider **не затирают**: запись идёт диффом с сохранением комментариев.
- .config-state.json и lastUserSha256 — детектор потери пользовательских настроек, а не
  триггер перезагрузки.
- Ни mcode-CLI, ни внешнего HTTP-эндпоинта для провайдеров нет: форма настроек ходит в
  рантайм по MessagePort IPC.

## Диагностика

Проверить YAML и ключ (значения не печатаются):

```sh
ruby -ryaml -e 'd=YAML.load_file(File.expand_path("~/.minimax/config.yaml"));
r=(d["custom_provider"]||{})["chatgpt-router"]; puts r ? "ok: " + r["models"].keys.length.to_s : "MISSING"'
```

Если модели не появились:

1. Переоткрой меню моделей или окно (renderer кэширует список ~5 секунд).
2. Проверь, что блок лежит именно в custom_provider, с отступом 2, и id модели в кавычках.
3. Убедись, что приложение читает этот data dir (~/.minimax), а не профиль.
4. Посмотри, что модели реально обслуживаются шлюзом: call_logs/usage_history с
   provider='codex' и логи ~/.heterion-router/gateway.log.YYYY-MM-DD (UTC).

## Убрать или переименовать

Удалить блок модели (или провайдера целиком) из config.yaml; подхват — на следующем
чтении. Если модель была выбрана в сессии, выбор нужно сменить отдельно.
