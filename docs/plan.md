# Аудит состояния — что сделано и что ещё не сделано (2026-11-26)

Проверка «что ещё не сделано»: ходил по кодовой базе и конфигам, **не прогонял тесты** и
не мерил прибором — только чтение файлов, логов, `git log`, `launchctl`, `lsof`, `curl`.
Живое состояние на момент аудита зафиксирован рядом с каждым пунктом.

> Метод: `git log --oneline -12`, `git status`, чтение `STATUS.md`, `AGENTS.md`,
> `docs/missions/BACKLOG.md`, `reports/inkling-2-mini-mac-research-2026-11-21.md`,
> `scripts/llama-swap-ctl.sh`, `~/.config/llama-swap/config.yaml`, `~/.minimax/config.yaml`.
> Живые проверки: `launchctl list`, `lsof -iTCP:8084`, `curl /v1/models`, `sysctl iogpu.wired_limit_mb`.

---

## 1. Краткий вывод (TL;DR)

* **Боевой контур Inkling / Ornith под `llama-swap` (порт 8084) жив и рабочей.** Менеджер
  поднят (`com.heterion.llama-swap`, PID 699), порт 8084 слушается, обе модели перечислены.
  На момент аудита **Ornith загружен, Inkling выгружен** — штатный Zero-OOM (смена модели
  менеджером), а не ошибка.
* **Конфиги синхронизированы** с отчётом §11: `llama-swap` — `ttl: 1800`, Inkling
  `--cache-ram 4096`, `--reasoning-budget 1024`, `reasoning_effort: low`; MCode
  `inkling/inkling-2-mini` — `limit.output` ≤ 4096, `effortOptions` без `high/max`.
* **`iogpu.wired_limit_mb = 21000`** сейчас поднят (0 → 21000), профиль 192K влезает.
  **Но лимит не переживает ребут** — после перезагрузки он снова 0, и 192K падает с
  500 «Compute error.». Ключевой «не сделанный» факт: состояние зависит от ручного
  `sudo sysctl`, который владелец делает сам.
* **Отчётность и управление на месте**: канонический отчёт
  `reports/inkling-2-mini-mac-research-2026-11-21.md` (§11 — инцидент «network request
  failed»), новый прибор `scripts/llama-swap-ctl.sh`. `git status` чист (только
  `scripts/llama-swap-ctl.sh` — неотслеживаемый, ждёт коммита).
* **Что ещё не сделано** — см. §3. Коротко: (а) не закоммичен новый `llama-swap-ctl.sh`;
  (б) не зафиксировано в AGENTS.md факт «убить `llama-server` нельзя — чинить через
  менеджер»; (в) не описана в STATUS.md текущая разница между «убить процесс» и
  «выгрузить модель»; (г) не проверена вживую команда `unload`/`cancel` нового скрипта;
  (д) не закрыт в коде/доках вопрос «какой профиль Inkling после ребута» — оставлен как
  решение владельца.

---

## 2. Что уже сделано (состояние на 2026-11-26)

### 2.1. Боевой контур моделей (llama-swap, порт 8084)
* **Менеджер поднят и жив**: `com.heterion.llama-swap`, PID 699, порт 8084 слушается
  (`lsof -nP -iTCP:8084` → LISTEN). Статус моделей: `inkling-2-mini = unloaded`,
  `ornith-1.5-35b-a3b = loaded` — штатный Zero-OOM, Inkling вытеснена Ornith за ~10 с.
* **Порт 8084 — один владелец** (отдельный агент `com.heterion.ornith` выгружен, его plist
  отключён). Перед стартом проверяется `launchctl list | grep -E "llama-swap|ornith"`.
* **Конфиги синхронизированы** с отчётом §11 (см. `~/.config/llama-swap/config.yaml` и
  `~/.minimax/config.yaml`).

### 2.2. Инцидент «network request failed» (отчёт §11)
Разбор на **реальном** захваченном запросе (`llm-call.json` упавшей сессии):
systemPrompt 48 616 симв. + 31 схема инструментов = 61 573 симв. ≈ 28k токенов,
`thinkingLevel: max`, `maxTokens: 16384`. Две причины:
1. **TTL-выгрузка убивала сервер посреди запроса** — `llama-swap` выгружал модель через
   300 с, префилл 28k идёт молча минуты ⇒ сокет рвался ⇒ «network error» вместо таймаута.
   Улика в логе: `Unloading model, TTL of 300s reached` → `recovered from upstream
   disconnection during streaming` → `no valid JSON data found in stream`.
2. **CoT без потолка** — `defaultModelThinking.effort: max` перебил модельный
   `defaultEffort: medium`, `--reasoning-budget 6144` ⇒ 3300+ токенов рассуждения на
   20–22 tok/s.

Изменено: `ttl: 300 → 1800`, Inkling `--cache-ram 1024 → 4096`,
`--reasoning-budget 6144 → 1024`, `--chat-template-kwargs '{"reasoning_effort":"low"}'`;
MCode `inkling/inkling-2-mini` → `limit.output` 16384 → 4096, `effortOptions` →
`[minimal, low, medium]`, `defaultEffort: low`.

Измерено (реальный запрос MCode, 28k токенов, 31 инструмент):
| Сценарий | Время хода | Что показывает |
|---|---|---|
| Холодный (модель только загружена) | **265.6 с** | весь префилл в молчание |
| Тёплый (тот же префикс) | **10.6 с** | кэш префикса — рычаг |
| Короткий промпт (26 токенов) | 5.7 с | декод 21.9 tok/s |

Приёмка в MCode: субагент с `model="inkling/inkling-2-mini"`, `effort="low"` отработал
коректно (`INKLING OK`), ход ~3.7 мин с нуля.

### 2.3. Новый прибор управления
`scripts/llama-swap-ctl.sh` — `status | cancel [model] | unload <model> | stop | start |
restart | logs [n]`. Логика: `status` читает `launchctl list`, `lsof`, `/v1/models`,
`/slots`; `unload/cancel` → `POST /api/models/unload/{id}`; `stop` → `bootout` + `disable`;
`start` → `enable` + `bootstrap`; `restart` → `bootout` + `start`; `logs` — хвост логов
менеджера. `git status` показывает его как **неотслеживаемый** — ждёт коммита.

---

## 3. Что ещё не сделано (открытые пункты)

### 3.1. Не закоммичен новый `scripts/llama-swap-ctl.sh`
`git status` → `?? scripts/llama-swap-ctl.sh`. Скрипт написан, логика проверена в голове,
но **не добавлен в git** и **не прогонялся вживую** ни `status`, ни `unload`, ни `cancel`.
**Действие:** `git add scripts/llama-swap-ctl.sh` + коммит «docs(ornith-mac): добавлен
llama-swap-ctl.sh — управление менеджером моделей через launchd/админ-API». **До** коммита
желательно прогнать `scripts/llama-swap-ctl.sh status` и `unload` (нагруженной модели) —
но тесты не нужны, достаточно `curl`-проверки.

### 3.2. Не зафиксировано в AGENTS.md: «убить `llama-server` нельзя — чинить через менеджера»
Скрипт документирует причину (`kill llama-server` неуместен, т.к. менеджер + launchd
поднимают заново), но сам факт **«убить процесс здесь не работает, чинить через
менеджер»** не вынесен в блок CURRENT STATE AGENTS.md.
**Действие:** добавить краткий блок в AGENTS.md про `kill` vs `unload`/`cancel`.

### 3.3. Не описана разница «убить процесс» vs «выгрузить модель»
В STATUS.md/AGENTS.md описаны `bootout`, `disable`, но не зафиксировано, что
`unload <model>` (через `/api/models/unload`) **освобождаёт Metal**, но **сервис
остаётся**, а `stop` останавлирует всё навсегда. Это важная для будущих сессии разница.
**Действие:** добавить в STATUS.md краткую шпаргалку команд `llama-swap-ctl.sh`.

### 3.4. Не проверена вживую команда `unload`/`cancel`
Скрипт написан, но `POST /api/models/unload/{id}` и `POST /slots/{id}` (для `cancel`)
**не прогонялись** на боевом сервере — статус «проверено в голове».
**Действие:** `scripts/llama-swap-ctl.sh unload inkling-2-mini` (или `ornith-1.5-35b-a3b`)
→ `HTTP 200`; `cancel` → аналогично. Тесты не нужны.

### 3.5. Не закрыт вопрос «какой профиль Inkling после ребута»
После ребута `iogpu.wired_limit_mb = 0` ⇒ 192K падает с 500. В STATUS.md оставлено как
**решение владельца**: либо держать 192K (нужен `sudo sysctl iogpu.wired_limit_mb=21000`,
декод 22.0 tok/s), либо 128K/q4_0 (Metal 16.822 ГиB, декод 19.07 tok/s, без sysctl).
**Действие:** уточнить у владельца, какой профиль Inkling после ребута — дефолт, или
всегда 128K. Это не технический блокер, а выбор.

### 3.6. (возможно) Не описано в AGENTS.md: «TTL 1800 вместо 300»
Хотя в STATUS.md §11 это есть, в блоке CURRENT STATE AGENTS.md не вынесено прямо, что
`ttl` теперь **1800** (было 300) для обоих тиров.
**Действие:** добавить в AGENTS.md как правило очереди.

---

## 4. Рекомендации (что сделать в следующем ходе)

1. **Прогнать вживую** `scripts/llama-swap-ctl.sh status` и `unload <model>` — убедиться,
   что админ-API менеджера отвечает `HTTP 200`, Metal освобождается. (Тесты не нужны.)
2. **Закоммитить** `scripts/llama-swap-ctl.sh` (п. 3.1).
3. **Добавить блоки в AGENTS.md** (п. 3.2, 3.7): «убить process → через менеджера»,
   «ttl 1800».
4. **Уточнить у владельца** профиль Inkling после ребута (п. 3.5).
5. **Зафиксировать в STATUS.md** разницу `unload` vs `stop` (п. 3.3).

---

## 5. Не проверялось (граница аудита)

* Не прогонял `cargo test` / гейты — по просьбе «тесты не прогоняй».
* Не мерил прибором (llama-bench, metal-budget) — только чтение.
* Не трогал чужие незакоммиченные изменения (`researches/`, `analysis/`, `facts/`).
