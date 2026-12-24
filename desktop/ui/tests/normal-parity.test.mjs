import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import * as data from "../src/views/models-limits-data.mjs";

// Synthetic payload shared with the GPUI test in
// desktop/gpui/src/views/models_limits.rs. No network, gateway, database or
// real credentials are touched.
const MIXED_CATALOG = [
  {
    provider: "example",
    count: 5,
    fetched_at: "2026-12-14 10:00:00",
    models: [
      {
        id: "m-fresh",
        context_length: 32768,
        connection_id: "c1",
        support: "supported",
        freshness: "fresh",
        source: null,
        as_of: "2026-12-14 09:59:00",
        last_seen: 1797242340,
        stale_at: null,
      },
      {
        id: "m-stale",
        context_length: null,
        connection_id: "c1",
        support: "supported",
        freshness: "stale",
        source: null,
        as_of: "2026-12-01 08:00:00",
        last_seen: 1796112000,
        stale_at: "2026-12-10 12:00:00",
        misses: 2,
        reason: "two_consecutive_misses",
      },
      {
        id: "m-fallback",
        context_length: 4096,
        connection_id: "",
        support: "unknown",
        freshness: "unknown",
        source: null,
        as_of: null,
        last_seen: null,
        stale_at: null,
      },
      {
        id: "m-empty-asof",
        context_length: 8192,
        connection_id: "c1",
        support: "supported",
        freshness: "fresh",
        source: null,
        as_of: "",
        stale_at: null,
      },
      {
        id: "m-bool-stale",
        context_length: 2048,
        connection_id: "c2",
        support: "supported",
        stale: true,
      },
    ],
  },
  {
    provider: "needs-key",
    count: 1,
    fetched_at: null,
    models: [
      {
        id: "m-needs",
        context_length: null,
        connection_id: "",
        support: "unknown",
        freshness: "stale",
        as_of: "2026-11-30 00:00:00",
        stale_at: "2026-12-10 00:00:00",
      },
    ],
  },
  {
    provider: "unsupported",
    count: 1,
    fetched_at: "2026-12-14 10:00:00",
    models: [
      {
        id: "m-unsupported",
        context_length: null,
        connection_id: "",
        support: "supported",
        freshness: "fresh",
        as_of: "2026-12-14 10:00:00",
        stale_at: null,
      },
    ],
  },
];

const MATRIX = [
  { id: "example", reason: "served" },
  { id: "needs-key", reason: "needs_key" },
  { id: "unsupported", reason: "not_a_chat_api" },
];

test("смешанный каталог: per-model as_of/freshness/stale и fallback fetched_at", () => {
  assert.equal(typeof data.modelRows, "function", "models-limits-data.mjs должен экспортировать modelRows");
  assert.ok(data.FRESHNESS_LABELS, "models-limits-data.mjs должен экспортировать FRESHNESS_LABELS");
  const { modelRows, FRESHNESS_LABELS } = data;
  const rows = modelRows(MIXED_CATALOG, MATRIX);
  assert.equal(rows.length, 7);
  const byId = Object.fromEntries(rows.map((row) => [row.provider + "/" + row.id, row]));

  const fresh = byId["example/m-fresh"];
  assert.equal(fresh.catalogAt, "2026-12-14 09:59:00", "per-model as_of wins over provider fetched_at");
  assert.equal(fresh.stale, false);
  assert.equal(fresh.freshness, "fresh");
  assert.equal(fresh.code, "listed");
  assert.equal(fresh.key, JSON.stringify(["example", "m-fresh"]));
  assert.equal(fresh.query, "example/m-fresh");

  const stale = byId["example/m-stale"];
  assert.equal(stale.catalogAt, "2026-12-01 08:00:00", "stale model keeps its own as_of");
  assert.equal(stale.stale, true, "freshness/stale_at marks the model stale");
  assert.equal(stale.freshness, "stale");
  assert.equal(stale.code, "listed", "stale freshness is not provider unsupported support");
  assert.equal(stale.reasonText, "Провайдер отвечает");

  const fallback = byId["example/m-fallback"];
  assert.equal(fallback.catalogAt, "2026-12-14 10:00:00", "missing as_of falls back to provider fetched_at");
  assert.equal(fallback.stale, false);
  assert.equal(fallback.freshness, "unknown");
  assert.equal(fallback.code, "listed");

  const emptyAsOf = byId["example/m-empty-asof"];
  assert.equal(emptyAsOf.catalogAt, "2026-12-14 10:00:00", "empty as_of falls back to fetched_at");
  assert.equal(emptyAsOf.stale, false);

  const boolStale = byId["example/m-bool-stale"];
  assert.equal(boolStale.catalogAt, "2026-12-14 10:00:00");
  assert.equal(boolStale.stale, true, "explicit stale flag is honoured");
  assert.equal(boolStale.freshness, "stale");
  assert.equal(boolStale.code, "listed");

  const needs = byId["needs-key/m-needs"];
  assert.equal(needs.catalogAt, "2026-11-30 00:00:00");
  assert.equal(needs.stale, true);
  assert.equal(needs.code, "needs_key", "provider support stays needs_key while freshness is separate");

  const unsupported = byId["unsupported/m-unsupported"];
  assert.equal(unsupported.catalogAt, "2026-12-14 10:00:00");
  assert.equal(unsupported.stale, false);
  assert.equal(unsupported.code, "unsupported");

  assert.equal(FRESHNESS_LABELS.fresh, "запись свежая");
  assert.equal(FRESHNESS_LABELS.stale, "запись устарела");
  assert.equal(FRESHNESS_LABELS.unknown, "свежесть неизвестна");
});

const repoRoot = fileURLToPath(new URL("../../../", import.meta.url));
const readRepo = (path) => readFileSync(repoRoot + path, "utf8");
const stripComments = (text) => text
  .replace(/<!--[\s\S]*?-->/g, "")
  .replace(/\/\*[\s\S]*?\*\//g, "")
  .replace(/^\s*\/\/.*$/gm, "");

function assertAbsent(source, values, label) {
  for (const value of values) {
    assert.ok(!source.includes(value), label + ": не должно быть " + JSON.stringify(value));
  }
}

function assertPresent(source, values, label) {
  for (const value of values) {
    assert.ok(source.includes(value), label + ": должно быть " + JSON.stringify(value));
  }
}

test("локаль GPUI: OAuth, графики, ключи и фильтры использования без английских остатков", () => {
  const oauth = stripComments(readRepo("desktop/gpui/src/views/providers/oauth.rs"));
  assertAbsent(oauth, [
    '"Browser"', '"Manual (code)"', '"No active session."',
    '"the gateway returned no login id"', '"OAuth login"',
    '"The link is generated only', '"Provider"', '"Method"',
    '"Generate link"', '"Cancel login"', '"Link"', '"Code"',
    '"verification link"', '"Verification URL"', '"Copy"',
    '"Open in browser"', '"Clipboard blocked', '"Copied ',
    '"account connected"',
  ], "GPUI OAuth");
  assertPresent(oauth, [
    '"Вход через OAuth"', '"Провайдер"', '"Способ входа"',
    '"Создать ссылку"', '"Отменить вход"', '"Ссылка"', '"Код"',
    '"Ссылка подтверждения"', '"Скопировать"', '"Открыть в браузере"',
    '"Нет активной сессии."', '"Буфер обмена недоступен', '"Скопировано',
  ], "GPUI OAuth");

  const chart = stripComments(readRepo("desktop/gpui/src/widgets/chart.rs"));
  assertAbsent(chart, [
    '"no data in this window"', '"no usage in this window"',
    '"time"', '"role"', '"share"',
    '"Jan"', '"Feb"', '"Mar"', '"Apr"', '"May"', '"Jun"',
    '"Jul"', '"Aug"', '"Sep"', '"Oct"', '"Nov"', '"Dec"',
  ], "GPUI chart");
  assertPresent(chart, [
    "Нет данных в этом окне", "Нет данных об использовании в этом окне",
    'header_cell("время"', 'header_cell("категория"', 'header_cell("доля"',
    '"янв"', '"фев"', '"мар"', '"апр"', '"май"', '"июн"',
    '"июл"', '"авг"', '"сен"', '"окт"', '"ноя"', '"дек"',
  ], "GPUI chart");

  const usage = stripComments(readRepo("desktop/gpui/src/views/usage.rs"));
  assertAbsent(usage, [
    'filter_chip("provider", provider', 'filter_chip("model", model',
    'format!("{name}: {value}")',
  ], "GPUI usage");
  assertPresent(usage, [
    'filter_chip("provider", "Провайдер"', 'filter_chip("model", "Модель"',
    'format!("{label}: {value}")',
  ], "GPUI usage");

  const keys = stripComments(readRepo("desktop/gpui/src/views/keys.rs"));
  assertAbsent(keys, ['"JS-only"'], "GPUI keys");
  assertPresent(keys, ['"старый формат"'], "GPUI keys");
});

test("локаль Svelte: язык документа, статус ключа, заголовки страниц и OAuth", () => {
  const html = readRepo("desktop/ui/index.html");
  assert.ok(html.includes('<html lang="ru">'), "index.html должен объявлять русскую локаль");
  assertAbsent(html, ['lang="en"'], "index.html");

  const keys = stripComments(readRepo("desktop/ui/src/views/Keys.svelte"));
  assertAbsent(keys, ['"JS-only"', ">JS-only<"], "Svelte keys");
  assertPresent(keys, ['"старый формат"', "<title>Ключи · Heterion Router</title>"], "Svelte keys");

  const providers = stripComments(readRepo("desktop/ui/src/views/Providers.svelte"));
  assertPresent(providers, [
    "<svelte:head><title>Провайдеры · Heterion Router</title></svelte:head>",
    "Вход через OAuth", "Отменить вход", "Ссылка OAuth", "Скопировать ссылку",
  ], "Svelte providers");
  assertAbsent(providers, ['"JS-only"', '"Copy"', '"Open in browser"'], "Svelte providers");

  const models = stripComments(readRepo("desktop/ui/src/views/ModelsLimits.svelte"));
  assertPresent(models, [
    "<svelte:head><title>Модели и лимиты · Heterion Router</title></svelte:head>",
    'lang="ru"', "Устарело ·", "FRESHNESS_LABELS[row.freshness]",
  ], "Svelte models-limits");
  assertAbsent(models, ['"JS-only"', "no data in this window", '"time"'], "Svelte models-limits");
});
