# MiniMax Code: горячая подгрузка кастомных провайдеров и моделей

- **Дата:** 2026-12-11
- **Предмет:** MiniMax Code desktop (Electron) 3.1.24 — `@mmx-agent/electron`
- **Приложение:** `/Applications/MiniMax Code.app/Contents/Resources/app.asar` (400 МБ)
- **Data dir:** `~/.minimax`, конфиг `~/.minimax/config.yaml`
- **Метод:** статический разбор распакованного `app.asar` + изолированный эксперимент
  на подменённом `HOME` (`/tmp/mmc-probe`), реальный `~/.minimax` не изменялся
- **Повод:** нужно завести кастомного провайдера `chatgpt-router`
  (baseURL `http://127.0.0.1:20128/v1`) с моделями `codex/*` **без перезапуска**
  приложения; хост запрещает агенту писать в `~/.minimax`.

> Секреты в отчёте отсутствуют: значения `apiKey` не печатались и не сохранялись.
> Ключ для нового провайдера берётся владельцем из уже существующей записи
> `custom_provider.heterion` в `~/.minimax/config.yaml`.

---

## 1. Главный вывод

**Механизм горячей подгрузки есть, и перезапуск приложения не требуется.**

Механизм не «watcher», а **pull по сигнатуре файла**: конфиг перечитывается при
каждом обращении к нему, если изменился `stat` файла. Внешний процесс может
безопасно писать `config.yaml` при запущенном приложении: изменения подхватываются
на следующем чтении, а последующая запись приложения внешние правки **не затирает**
(проверено экспериментом, §5).

Чего при этом **нет**: `fs.watch`/`chokidar` на `config.yaml` вообще, `mcode`-CLI
для управления провайдерами, и внешнего TCP-доступа к API настроек.

---

## 2. Механизм подгрузки

### 2.1 Сигнатура файла

`node_modules/@mavis/config/dist/config-file-signature.js:6-14`

```js
export function configFileSignature(configPath) {
    try {
        const value = fs.statSync(configPath);
        return `${configPath}:${value.ino}:${value.size}:${value.mtimeMs}:${value.ctimeMs}`;
    }
    catch { return 'missing'; }
}
```

Комментарий в коде прямо называет цель: «Another runtime sharing the profile
(Desktop and TUI) may rewrite config.yaml; a changed signature makes the in-process
cache re-read it.»

### 2.2 Кэш конфига с проверкой сигнатуры

`node_modules/@mavis/config/dist/config.js:912-938`

```js
let cachedConfigSignature;
export function getConfig() {
    const signature = configFileSignature(getConfigPath());
    if (_cached && signature === cachedConfigSignature)
        return _cached;          // кэш валиден только пока файл не менялся
    _cached = null;
    ...
    const readSignature = configFileSignature(getConfigPath());
    const file = readConfigFileForResolve(getConfigPath());
    ...
    _cached = ...;
    cachedConfigSignature = readSignature;
    return _cached;
}
```

Сигнатура включает `mtimeMs`/`ctimeMs`/`ino`/`size` — любое внешнее касание файла
инвалидирует кэш. `resetConfig()` (`config.js:909-911`) существует как явный сброс,
но для внешней записи он не нужен.

### 2.3 Кто читает конфиг в рантайме

- `local-runtime-v2/dist/http/host/host-environment.js:36` и `http/host/initialize.js:152`:
  `configGetter: options.configGetter ?? (() => getConfig())`
- `service/model-system/initialize.js:93-99` — `providerConfigGetter` / `byokConfigGetter`
- `service/model-system/management/service.js:66-84, 117-121` — списки провайдеров
  строятся из живого конфига
- `http/host/routes/models.js:16-23` — `GET /minimax-desktop/api/v1/models/list`
  читает конфиг на каждый запрос
- `http/host/routes/model-selection-write.js:26-49` — проверка доступности модели
  при записи выбора
- `service/model-system/resolution/local-model-resolver.js:59-62` — кэша проверки нет,
  `byokConfigGetter()` зовётся на каждом вызове

### 2.4 Чего нет

| Искали | Результат |
|---|---|
| `fs.watch` / `watchFile` / `chokidar` на `config.yaml` | **Отсутствует.** Единственный `watchFile` в asar — `oauth-core/dist/auth-core.js:394` (oauth-стейт). Остальные `watch()` — workspace / skill / bunny-каталоги |
| `reloadConfig` / `refreshConfig` / `invalidateConfig` | Отсутствует. Единственный `configCache` — `service/web-fetch/routing/web-fetch-router.js` (не про конфиг) |
| `mcode` CLI для провайдеров | Не существует. `cli-service.js:540` — in-process поверхность (`local/app.js:3` → `runtime.js:280`), не пользовательский бинарь. В `PATH` нет `mcode`; в `~/.minimax/bin` только `mcode-tools`, `mavis-trash`, `limactl` |
| Внешний HTTP-эндпоинт записи | `POST /minimax-desktop/api/v1/model-providers/user/create` есть (`thrift-gen/dist/generated/desktop-service/routes.js:62638`), но транспорт — MessagePort IPC renderer↔utility (`dist/main/modules/local-runtime/utility/utility-server.js:1-19`), не сокет. TCP-слушатель в проде только у диагностического sidecar, выключенного по умолчанию (`dist/main/modules/local-runtime/index.js:315-317`: `MAVIS_ELECTRON_ENABLE_DIAGNOSTIC_SIDECAR === '1'`) |
| `registerProvider` / `recipes` | Не существует |

---

## 3. `.config-state.json` и `lastUserSha256` — это не перезагрузка

**Дело не в reload-механизме.** Это детектор потери пользовательских настроек.

- Пишет: `node_modules/@mavis/config/dist/config-file-state.js:338-347`
  (внутри `trackConfigFileLifecycle`, вызываемой из `getConfig()` — `config.js:927`)
- Читает/сравнивает: там же, `config-file-state.js:321` и `:341-342`
- Путь: `config-state-paths.js:6` — `CONFIG_STATE_FILE = '.config-state.json'`

```js
const userContent = afterSha256 !== undefined && !empty &&
    (write.copied === true || afterSha256 !== generatedSha256);
...
if (pending && (acknowledged || (userContent && afterSha256 === state.lastUserSha256))) {
    clearResetPending(configPath);   // единственное «сравнение» lastUserSha256
    pending = false;
}
...
if (userContent) {
    if (!state.hadUserSettings) patch.hadUserSettings = true;
    if (state.lastUserSha256 !== afterSha256) patch.lastUserSha256 = afterSha256;
    ...
}
```

`lastUserSha256` — отпечаток байтов пользовательского конфига; отвечает только на
вопрос «пользователь вернул на место тот же самый файл после удаления?». Расхождение
хеша **не запускает перезагрузку** — оно лишь обновляет запись.

Побочно: `.config-state.json` обновляется на каждом чтении конфига, поэтому его
mtime меняется сам по себе; на `config.yaml` это не влияет.

---

## 4. Может ли приложение само переписать config.yaml

`config.js:805-824` (`ensureConfigFile`) → `prepareConfigFileForRead`
(`config.js:900-908`) вызывает две миграции, способные переписать файл:

1. **`migrateLegacyByokProvidersOnDisk`** (`byok-config.js:157-227`) — переносит
   BYOK-подобные записи из `provider.*` в `custom_provider.*`; пишет через `yaml.dump`
   (теряет комментарии). Срабатывает только если в `provider.*` есть запись с
   `options.apiKey` + `options.baseURL` + `models` (`byok-config.js:341-347`),
   отсутствующая среди managed. В текущем `provider:` только `minimax` (managed) →
   **не срабатывает**. Дополнительно `providerId === 'minimax' || 'minimax_api'`
   отсекается на `byok-config.js:333-334`.
2. **`syncManagedPresetBaseUrl`** (`config.js:608-635`) — принудительно возвращает
   `provider.minimax.options.baseURL` к preset-URL. Текущий baseURL
   `https://agent.minimax.io/mavis/api/v1/llm/v1` = preset `en-prod`
   (`config.js:574-583`) → **не срабатывает**.

Плюс `rewriteConfigOnDisk(configPath, migrateLegacyMemoryOffToV2, ...)`
(`config.js:815`) — только при `memory.enabled === false` без явной версии
(`memory-config.js:59-61`). В конфиге `memory.enabled: true` → **не срабатывает**.

**Итог: при текущем конфиге приложение само `config.yaml` не переписывает.**
Наблюдаемое «mtime меняется без правок» вероятнее всего — запись
`provider.minimax` от официального model-config sync
(`replaceLocalManagedMinimaxProvider` → `withLockedConfig`,
`local-model-provider-write.js:247-279`; вызов из `official-model-config-sync.js`
через `desktop-service-handler.js:57` и `host.js:168`). Он пишет **только**
`provider.minimax` и `defaultModel`/`defaultLightModel`
(`local-model-provider-write.js:34-47`) — `custom_provider` не трогает, но mtime
файла меняется.

---

## 5. Эксперимент: внешняя запись подхватывается и не затирается

Песочница `/tmp/mmc-probe`, `HOME` подменён, реальный `~/.minimax` не тронут.

**Тест A — внешняя запись подхватывается:**

```
read1 providers: [ 'demo' ]
read1 models:    [ 'a/one' ]
--- внешний append ---
read2 providers: [ 'demo', 'other' ]
read2 new models:[ 'b/two' ]
```

**Тест B — запись приложения поверх внешней:**

```
BEFORE app write, providers: [ 'demo', 'other' ]
AFTER  app write, providers: [ 'demo', 'other' ]
AFTER  app write, other models: [ 'b/two' ]   ← внешний провайдер УЦЕЛЕЛ
AFTER  app write, demo name: Renamed Demo
```

Причина — дифф-правка с сохранением комментариев:
`comment-preserving-config-write.js:43-70` + `collectConfigEdits` (`:209-236`)
вычисляет дифф `previous → next` и применяет только изменённые пути к исходному
тексту. Внешне добавленный ключ в дифф не попадает → не затирается.

---

## 6. Риски внешней записи и как их снять

| Риск | Механизм | Что делать |
|---|---|---|
| Гонка с writer'ом приложения | Приложение пишет под `proper-lockfile` (`local-model-provider-write.js:254-257`), сериализуя только свои записи; внешний писатель лок не берёт | Писать, когда приложение не пишет конфиг; после записи перечитать файл и убедиться, что свой блок на месте |
| Неатомарная запись | Приложение пишет атомарно (temp + `rename`, `local-model-provider-write.js:280-303`; `private-config-file.js:52-58`) | Писать атомарно: temp-файл в том же каталоге + `mv` |
| Потеря комментариев | `yaml.dump` в `byok-config.js:216` — только в пути legacy-миграции, здесь не срабатывает | Добавлять свой блок, не трогая чужие строки |
| Хост запрещает агенту писать в `~/.minimax` | Проверено: запись блокируется guard'ом («This path is the running MiniMax Code app's own state») | Правку делает владелец, не агент |

---

## 7. Как добавить провайдера и модели без перезапуска

### Вариант A (штатный, рекомендуемый) — через UI приложения

`Settings → Model providers → Add provider` →
`POST /minimax-desktop/api/v1/model-providers/user/create` (`routes.js:62638`) →
`http/controllers/model-provider.controller.js:98-113` →
`service/model-system/management/service.js:161-163` →
`service-custom-provider-operations.js:19-63` (`createUserProvider`) →
`updateByokConfig` → `updateLocalByokConfig`
(`@mavis/config/dist/local-model-provider-write.js:93-127`) →
`withLockedConfig` (`:247-279`): лок → запись → `resetConfig()` → `getConfig()`.

**Добавление моделей в существующий провайдер** — тот же путь через update:
`POST /minimax-desktop/api/v1/model-providers/user/:provider_id/update` →
`controller.js:115-130` → `updateUserProvider`
(`service-custom-provider-operations.js:64-107`) → `updateByokConfig` →
`withLockedConfig`.

### Вариант B (внешний процесс) — правка `config.yaml` напрямую

Целевой блок (по форме существующей записи `heterion`, `config.yaml:198-224`):

```yaml
custom_provider:
  chatgpt-router:
    kind: custom
    enabled: true
    name: ChatGPT Router
    api: openai-completions
    options:
      baseURL: http://127.0.0.1:20128/v1
      apiKey: <ключ владельца — копируется из custom_provider.heterion>
      authMode: api-key
    models:
      "codex/gpt-6.2-sol":
        name: "GPT-6.2 Sol"
        enabled: true
        configuration_source: manual
        reasoning: true
        tool_call: true
        temperature: true
        attachment: true
        modalities:
          input: [ text, image ]
          output: [ text ]
        limit:
          context: 500000
          output: 65536
        thinking:
          effortOptions: [ low, medium, high, xhigh, max ]
          defaultEffort: high
      # …остальные 7 моделей; у Astra/Terra — defaultEffort: medium
```

Ограничения по форме, проверенные по коду:

- **Ключ модели с `/`** допустим: YAML требует кавычки (`"codex/gpt-6.2-sol"`), как
  уже сделано для `"heterion-router/auto"` (`config.yaml:208`). Разбор ключа —
  `parseSourceQualifiedModelKey` (`model-key.js:19-27`): режет по **первому** `/`,
  то есть `providerId = custom_provider:chatgpt-router`,
  `modelId = codex/gpt-6.2-sol`.
- **`api`** из белого списка `MODEL_PROVIDER_APIS` (`identity.js:33-38`):
  `anthropic-messages`, `openai-completions`, `openai-responses`,
  `google-generative-ai`.
- **`thinking.effortOptions`** сортируются при парсинге (`byok-config.js:125` →
  `sortThinkingEffortOptions`, `shared/dist/thinking-effort.js:34-50`); порядок
  `low…max` уже канонический. `defaultEffort` — наряду с `effortOptions`; без него
  `defaultEffort` в `thinking` не пережил бы нормализацию
  (`byok-config.js:96-130`).
- **`limit`** — только `context` и `output` (`service-input.js:215-227`).
- **Ключ провайдера** не должен совпадать с зарезервированными
  (`provider-key.js:10-17`): `minimax`, `minimax_api`, `openai-codex`, `provider`,
  `custom_provider`. `chatgpt-router` свободен.

### Что нужно для подхвата без перезапуска

| Что | Нужен рестарт? |
|---|---|
| Чтобы рантайм увидел нового провайдера | **Нет.** Следующий `getConfig()` перечитает файл (сигнатура изменилась) |
| Чтобы модель появилась в списке выбора | **Нет** в рантайме. Renderer кэширует список (`react-query` `staleTime: 5e3`, `out/_next/static/chunks/21935-…js`; кэш источника `O` в `87373-…js`, сбрасывается `clearCache`/`invalidateModels`). Нужно открыть заново меню выбора модели или переоткрыть окно |
| Чтобы модель заработала в **текущей** сессии | Модель надо **выбрать**: выбор пишется в сессию (`routes/models.js:36-56` → `updateSession`) — отдельное действие, не рестарт |
| Чтобы новый провайдер появился в списке провайдеров | **Нет** — `listUserModelProviders` (`service.js:117-121`) читает конфиг на каждом вызове |

**Перезапуск приложения не нужен ни в одном варианте.** Нужен только выбор новой
модели в сессии.

---

## 8. Карта доказательств

| Файл:строка (внутри app.asar) | Что доказывает |
|---|---|
| `@mavis/config/dist/config-file-signature.js:6-14` | Сигнатура `stat` — основа подгрузки |
| `@mavis/config/dist/config.js:912-938` | `getConfig()` перечитывает файл при смене сигнатуры |
| `@mavis/config/dist/config.js:909-911` | `resetConfig()` — явный сброс кэша |
| `@mavis/local-runtime-v2/dist/http/host/host-environment.js:36`, `http/host/initialize.js:152` | Рантайм читает конфиг через `() => getConfig()` |
| `@mavis/local-runtime-v2/dist/service/model-system/management/service.js:66-84,117-121` | Списки провайдеров из живого конфига |
| `@mavis/local-runtime-v2/dist/http/host/routes/models.js:16-23` | `GET /minimax-desktop/api/v1/models/list` читает конфиг на каждый запрос |
| `@mavis/local-runtime-v2/dist/http/host/routes/model-selection-write.js:26-49` | Проверка доступности модели при записи выбора |
| `@mavis/config/dist/config-file-state.js:279-349` (`:321`, `:338-347`) | `lastUserSha256` — детектор потери настроек, не триггер перезагрузки |
| `@mavis/config/dist/config-state-paths.js:6` | Путь `.config-state.json` |
| `@mavis/config/dist/local-model-provider-write.js:93-127,247-279,280-303` | Запись BYOK: лок → атомарная запись → `resetConfig()` |
| `@mavis/config/dist/comment-preserving-config-write.js:43-70,209-236` | Дифф-правка: внешние ключи не затираются |
| `@mavis/config/dist/byok-config.js:157-227` (`:333-334`, `:341-347`) | Legacy-миграция `provider.*` → `custom_provider.*`; здесь не срабатывает |
| `@mavis/config/dist/config.js:608-635` | `syncManagedPresetBaseUrl` — здесь не срабатывает |
| `@mavis/config/dist/config.js:574-583` | `PRESET_BASE_URLS`, `en-prod` = текущий baseURL |
| `@mavis/config/dist/memory-config.js:59-61` | Условие legacy-миграции memory (не срабатывает) |
| `@mavis/local-runtime-v2/dist/http/desktop/desktop-model-provider-service.js:134-147` | `createUserModelProvider` (UI-путь) |
| `@mavis/local-runtime-v2/dist/service/model-system/management/service-custom-provider-operations.js:19-107` | `createUserProvider` / `updateUserProvider` |
| `@mavis/local-runtime-v2/dist/service/model-system/management/service-input.js:77-106,215-227` | Форма model-input: `limit` только `context`/`output` |
| `@mavis/local-runtime-v2/dist/service/model-system/management/provider-key.js:10-45` | Зарезервированные ключи провайдеров, slugify |
| `@mavis/local-runtime-v2/dist/service/model-system/identity.js:33-38` | Белый список `api` |
| `@mavis/local-runtime-v2/dist/service/model-system/resolution/model-key.js:19-27` | Разбор ключа `provider/model` по первому `/` |
| `@mavis/config/dist/byok-config.js:79-140` | Нормализация `thinking` (`effortOptions` / `defaultEffort`) |
| `@mavis/shared/dist/thinking-effort.js:34-50` | Каноническая сортировка уровней усиления |
| `dist/main/modules/local-runtime/index.js:315-317,390-430,799` | Диагностический sidecar выключен; внешнего TCP-доступа к API нет |
| `dist/main/modules/local-runtime/utility/utility-server.js:1-19` | Транспорт рантайма — MessagePort IPC, не сокет |
| `@mavis/thrift-gen/dist/generated/desktop-service/routes.js:62638` | Путь `POST /minimax-desktop/api/v1/model-providers/user/create` |

---

## 9. Границы проверки

- **Не проверял живым HTTP-вызовом** ответ `POST /minimax-desktop/api/v1/model-providers/user/create`
  в уже запущенном приложении: маршрут — IPC, не сокет, и к внутреннему транспорту
  я не подключался. Цепочка `createUserProvider → updateLocalByokConfig →
  withLockedConfig` прочитана по коду и подтверждена экспериментом на
  низкоуровневом `updateLocalByokConfig`.
- **Не проверял**, подхватывает ли renderer нового провайдера без переоткрытия
  окна: кэш renderer'а (`react-query staleTime: 5e3` + кэш источника) живёт в
  UI-слое, я его не запускал. Рантайм-часть (каталог моделей, резолвер, выбор
  модели) подхват подтверждён.
- **Не установлен** точный источник наблюдаемого «mtime меняется без правок».
  Наиболее вероятен — `replaceLocalManagedMinimaxProvider` от официального
  model-config sync (`local-model-provider-write.js:34-47`), переписывающий только
  `provider.minimax`. TTL-триггер не замерялся.
- `~/.minimax/config.yaml` **читался** (структура и ключи; значения секретов не
  выводились) и **не изменялся**. Попытка записи из эксперимента была
  заблокирована guard'ом хоста — это ограничение среды, а не дефект приложения.
- `app.asar` распакован в `/tmp/mmc-asar` (28049 файлов); распаковка дала ошибку
  только на трёх `.node`-пребайлдах win32/darwin-x64 из `app.asar.unpacked` — на
  JS-логику не влияет.
- `mcode` CLI в этой сборке не существует; `CliService` (`local/cli-service.js:540`)
  — внутренняя поверхность, вызываемая из процесса рантайма, не пользовательский
  бинарь.

---

## 10. Рекомендуемый следующий шаг

Правку `custom_provider.chatgpt-router` делает **владелец** (агент писать в
`~/.minimax` запрещено) — атомарно: temp-файл в `~/.minimax` + `mv`, блок
`custom_provider` добавить рядом с существующими, не трогая чужие строки и
комментарии. После записи — открыть меню выбора модели (или переоткрыть окно),
убедиться, что `chatgpt-router` и его 8 моделей в списке, выбрать нужную.
Перезапуск приложения не требуется.