import test from "node:test";
import assert from "node:assert/strict";
import {
  PAGE_SIZE,
  REFRESH_MS,
  nearestReset,
  number,
  percentage,
  reanchor,
  snapshotReader,
  timestamp,
  utc,
} from "../src/views/models-limits-data.mjs";

// All payloads, IDs and errors below are synthetic. The stubs never touch the
// network, the gateway or the filesystem; they return only hand-written values.

const SOURCES = {
  catalog: ["/api/providers/catalog", "providers"],
  matrix: ["/api/providers", "matrix"],
  accounts: ["/api/accounts/quota", "accounts"],
  quotas: ["/api/providers/quota", "providers"],
  connections: ["/api/connections", "connections"],
};
const SOURCE_IDS = Object.keys(SOURCES);

function deferred() {
  let resolve;
  let reject;
  const promise = new Promise((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function makeState() {
  const snapshots = Object.fromEntries(SOURCE_IDS.map((id) => [id, { rows: null }]));
  const events = [];
  const publish = (source, patch) => {
    events.push({ source, ...patch });
    snapshots[source] = { ...snapshots[source], ...patch };
  };
  const reset = () => {
    for (const id of SOURCE_IDS) snapshots[id] = { rows: null };
    events.length = 0;
  };
  return { snapshots, events, publish, reset };
}

function bodyFor(source, version) {
  switch (source) {
    case "catalog":
      return {
        providers: [{
          provider: "synth",
          fetched_at: "2026-12-14 10:00:00",
          models: [{ id: "synth-model-" + version, context_length: 32768 }],
        }],
      };
    case "matrix":
      return { matrix: [{ id: "synth", reason: "served", version }] };
    case "accounts":
      return {
        connection_error: null,
        accounts: [{
          connection_id: "synth-conn-1",
          provider: "synth",
          status: "fresh",
          reading: {
            short_remaining_pct: 0.4,
            weekly_remaining_pct: version === 1 ? 42 : 61,
            short_reset_at: 1797242400,
            weekly_reset_at: 1797246000,
            checked_at: 1797242700,
          },
          version,
        }],
      };
    case "quotas":
      return {
        providers: [{
          provider: "synth",
          connection_id: "synth-conn-1",
          window: "weekly",
          remaining_percentage: version === 1 ? 42 : 61,
          resets_at: "2026-12-21 10:00:00",
          measured_at: "2026-12-14 10:00:00",
          version,
        }],
      };
    case "connections":
      return {
        connections: [{ id: "synth-conn-1", provider: "synth", name: "Синтетический аккаунт", version }],
      };
    default:
      throw new Error("unexpected synthetic source: " + source);
  }
}

const flush = () => new Promise((resolve) => setImmediate(resolve));

test("контракт страницы: размер страницы 25 и тик обновления 60 с", () => {
  assert.equal(PAGE_SIZE, 25);
  assert.equal(REFRESH_MS, 60_000);
});

test("частичный отказ 503 и connection_error сохраняют прошлый успешный снимок, соседние источники обновляются", async () => {
  const state = makeState();
  const calls = [];
  let phase = 1;
  const getJson = async (path, key, signal) => {
    calls.push({ path, key, signal });
    const source = SOURCE_IDS.find((id) => SOURCES[id][0] === path);
    assert.ok(source, "неизвестный синтетический путь " + path);
    if (phase === 2 && source === "catalog") {
      const error = new Error("synthetic backend body must not leak");
      error.status = 503;
      throw error;
    }
    if (phase === 2 && source === "accounts") {
      return { accounts: [], connection_error: "synthetic storage detail must not leak" };
    }
    return bodyFor(source, phase);
  };

  const reader = snapshotReader(getJson, "synthetic-session-key", state.publish);
  for (const id of SOURCE_IDS) await reader.read(id);

  assert.deepEqual(calls.map((c) => c.path), SOURCE_IDS.map((id) => SOURCES[id][0]));
  assert.ok(calls.every((c) => c.key === "synthetic-session-key"));
  assert.ok(calls.every((c) => c.signal instanceof AbortSignal && !c.signal.aborted));
  const first = {};
  for (const id of SOURCE_IDS) {
    const snap = state.snapshots[id];
    assert.equal(snap.loading, false);
    assert.equal(snap.error, "");
    assert.equal(typeof snap.updated, "number");
    assert.equal(snap.rows[0].version ?? 1, 1);
    first[id] = { rows: snap.rows, updated: snap.updated };
  }

  phase = 2;
  for (const id of SOURCE_IDS) await reader.read(id);
  assert.equal(calls.length, 10);
  assert.ok(calls.every((c) => c.signal instanceof AbortSignal && !c.signal.aborted));

  // failed source keeps rows and last success timestamp; error is classified
  assert.equal(state.snapshots.catalog.rows, first.catalog.rows);
  assert.equal(state.snapshots.catalog.updated, first.catalog.updated);
  assert.equal(state.snapshots.catalog.error, "HTTP 503");
  assert.equal(state.snapshots.catalog.loading, false);
  assert.ok(!state.snapshots.catalog.error.includes("synthetic"));

  assert.equal(state.snapshots.accounts.rows, first.accounts.rows);
  assert.equal(state.snapshots.accounts.updated, first.accounts.updated);
  assert.equal(state.snapshots.accounts.error, "Хранилище подключений недоступно");
  assert.equal(state.snapshots.accounts.loading, false);
  assert.ok(!state.snapshots.accounts.error.includes("synthetic"));

  // the three healthy sources refreshed in the same generation
  for (const id of ["matrix", "quotas", "connections"]) {
    const snap = state.snapshots[id];
    assert.equal(snap.error, "");
    assert.equal(snap.loading, false);
    assert.equal(snap.rows[0].version, 2);
    assert.notEqual(snap.rows, first[id].rows);
  }
});

test("ошибка формата, сбой транспорта и HTTP-статус не стирают снимок и не пробрасывают сырой текст", async () => {
  const state = makeState();
  let mode = "ok";
  const getJson = async () => {
    if (mode === "ok") return { providers: [{ provider: "synth", models: [{ id: "m1" }] }] };
    if (mode === "shape") return { providers: "synthetic wrong shape" };
    if (mode === "network") throw new Error("synthetic transport body must not leak");
    if (mode === "status") {
      const error = new Error("synthetic status body must not leak");
      error.status = 503;
      throw error;
    }
    throw new Error("unexpected synthetic mode");
  };
  const reader = snapshotReader(getJson, "key", state.publish);
  await reader.read("catalog");
  const rows = state.snapshots.catalog.rows;
  const updated = state.snapshots.catalog.updated;

  mode = "shape";
  await reader.read("catalog");
  assert.equal(state.snapshots.catalog.error, "Неожиданный формат снимка");
  assert.equal(state.snapshots.catalog.rows, rows);
  assert.equal(state.snapshots.catalog.updated, updated);
  assert.equal(state.snapshots.catalog.loading, false);

  mode = "network";
  await reader.read("catalog");
  assert.equal(state.snapshots.catalog.error, "Не удалось прочитать ответ шлюза");
  assert.ok(!state.snapshots.catalog.error.includes("synthetic"));
  assert.equal(state.snapshots.catalog.rows, rows);
  assert.equal(state.snapshots.catalog.updated, updated);

  mode = "status";
  await reader.read("catalog");
  assert.equal(state.snapshots.catalog.error, "HTTP 503");
  assert.ok(!state.snapshots.catalog.error.includes("synthetic"));
  assert.equal(state.snapshots.catalog.rows, rows);
  assert.equal(state.snapshots.catalog.updated, updated);

  mode = "ok";
  await reader.read("catalog");
  assert.equal(state.snapshots.catalog.error, "");
  assert.equal(state.snapshots.catalog.loading, false);
  assert.deepEqual(state.snapshots.catalog.rows, rows);
});

test("повтор источника во время чтения не дублирует запрос, а повтор после ошибки читает только его", async () => {
  const state = makeState();
  const calls = [];
  const gate = deferred();
  let failAccounts = true;
  const getJson = (path, key, signal) => {
    calls.push({ path, key, signal });
    if (path === "/api/providers/catalog") return gate.promise;
    if (path === "/api/accounts/quota") {
      if (failAccounts) {
        const error = new Error("synthetic accounts failure");
        error.status = 503;
        return Promise.reject(error);
      }
      return Promise.resolve({
        connection_error: null,
        accounts: [{ connection_id: "synth-conn-1", provider: "synth", status: "fresh" }],
      });
    }
    return Promise.reject(new Error("unexpected synthetic path " + path));
  };
  const reader = snapshotReader(getJson, "key", state.publish);

  const first = reader.read("catalog");
  const duplicate = reader.read("catalog");
  const duplicateAgain = reader.read("catalog");
  assert.equal(calls.length, 1);
  assert.equal(calls[0].path, "/api/providers/catalog");
  const loadingEvents = state.events.filter((e) => e.source === "catalog" && e.loading === true);
  assert.equal(loadingEvents.length, 1);
  await Promise.all([duplicate, duplicateAgain]);
  assert.equal(state.snapshots.catalog.loading, true);
  assert.equal(state.snapshots.catalog.rows, null);

  gate.resolve(bodyFor("catalog", 1));
  await first;
  assert.equal(calls.length, 1);
  assert.equal(state.snapshots.catalog.loading, false);
  assert.equal(state.snapshots.catalog.rows.length, 1);
  assert.equal(state.snapshots.catalog.rows[0].models[0].id, "synth-model-1");

  // a new explicit refresh after settlement is allowed
  await reader.read("catalog");
  assert.equal(calls.length, 2);

  // single-source retry after an error reads that endpoint only
  await reader.read("accounts");
  const afterFailure = calls.length;
  assert.equal(state.snapshots.accounts.error, "HTTP 503");
  assert.equal(state.snapshots.accounts.rows, null);
  failAccounts = false;
  await reader.read("accounts");
  assert.equal(calls.length, afterFailure + 1);
  assert.equal(calls.at(-1).path, "/api/accounts/quota");
  assert.equal(state.snapshots.accounts.error, "");
  assert.equal(state.snapshots.accounts.loading, false);
  assert.equal(state.snapshots.accounts.rows.length, 1);
  assert.equal(state.snapshots.catalog.rows[0].models[0].id, "synth-model-1");
});

test("close отменяет незавершённые чтения, а поздние успех и ошибка прошлой сессии игнорируются", async () => {
  const state = makeState();
  const gates = { catalog: deferred(), matrix: deferred() };
  const callsA = [];
  const readerA = snapshotReader((path, key, signal) => {
    callsA.push({ path, key, signal });
    if (path === "/api/providers/catalog") return gates.catalog.promise;
    if (path === "/api/providers") return gates.matrix.promise;
    throw new Error("unexpected synthetic path " + path);
  }, "session-A", state.publish);

  const pendingA = [readerA.read("catalog"), readerA.read("matrix")];
  assert.equal(callsA.length, 2);
  assert.ok(callsA.every((c) => c.key === "session-A"));
  assert.ok(callsA.every((c) => c.signal instanceof AbortSignal && !c.signal.aborted));
  readerA.close();
  assert.ok(callsA.every((c) => c.signal.aborted));

  // next session: fresh state and a fresh reader, as the component does on key change
  state.reset();
  const gateB = deferred();
  const callsB = [];
  const readerB = snapshotReader((path, key, signal) => {
    callsB.push({ path, key, signal });
    return gateB.promise;
  }, "session-B", state.publish);
  const pendingB = readerB.read("catalog");
  assert.equal(callsB.length, 1);
  assert.equal(callsB[0].key, "session-B");
  assert.ok(callsB[0].signal instanceof AbortSignal && !callsB[0].signal.aborted);

  gateB.resolve({ providers: [{ provider: "session-b", models: [{ id: "fresh" }] }] });
  await pendingB;
  const expectedRows = state.snapshots.catalog.rows;
  const expectedUpdated = state.snapshots.catalog.updated;
  assert.equal(expectedRows[0].provider, "session-b");
  assert.equal(state.snapshots.catalog.error, "");
  assert.equal(state.snapshots.catalog.loading, false);
  const eventsAfterB = state.events.length;

  // late success and late failure from the closed session must not publish
  gates.catalog.resolve({ providers: [{ provider: "stale-session-a", models: [] }] });
  const lateError = new Error("synthetic late failure must not leak");
  lateError.status = 503;
  gates.matrix.reject(lateError);
  await Promise.all(pendingA);
  await flush();

  assert.equal(state.events.length, eventsAfterB);
  assert.equal(state.snapshots.catalog.rows, expectedRows);
  assert.equal(state.snapshots.catalog.updated, expectedUpdated);
  assert.equal(state.snapshots.catalog.error, "");
  assert.equal(state.snapshots.catalog.loading, false);
  assert.equal(state.snapshots.matrix.rows, null);
  assert.equal(state.snapshots.matrix.error, undefined);
  assert.equal(state.snapshots.matrix.loading, undefined);
});

test("доли, ноль, отсутствие замера и форматирование процентов", () => {
  assert.equal(percentage(null), "Нет замера");
  assert.equal(percentage(undefined), "Нет замера");
  assert.equal(percentage(Number.NaN), "Нет замера");
  assert.equal(percentage(Number.POSITIVE_INFINITY), "Нет замера");
  assert.equal(percentage(Number.NEGATIVE_INFINITY), "Нет замера");
  assert.equal(percentage("0.4"), "Нет замера");
  assert.equal(percentage(0), "0 %");
  assert.equal(percentage(0.001), "<1 %");
  assert.equal(percentage(0.4), "<1 %");
  assert.equal(percentage(0.5), "<1 %");
  assert.equal(percentage(0.999), "<1 %");
  assert.equal(percentage(1), "1 %");
  assert.equal(percentage(1.5), "1,5 %");
  assert.equal(percentage(23.5), "23,5 %");
  assert.equal(percentage(42), "42 %");
  assert.equal(percentage(100), "100 %");
  assert.equal(number(0), "0");
  assert.equal(number(32768).replace(/\s/g, " "), "32 768");
});

test("UTC: Unix-секунды, миллисекунды, SQL/ISO даты, отказ от относительных и неполных значений", () => {
  const expected = "14.12.2026, 10:00:00 UTC";
  assert.equal(timestamp(1797242400), 1797242400000);
  assert.equal(timestamp("1797242400"), 1797242400000);
  assert.equal(timestamp(1797242400000), 1797242400000);
  assert.equal(timestamp("1797242400000"), 1797242400000);
  assert.equal(timestamp("2026-12-14 10:00:00"), 1797242400000);

  for (const value of [
    1797242400,
    "1797242400",
    1797242400000,
    "1797242400000",
    "2026-12-14 10:00:00",
    "2026-12-14T10:00:00Z",
    "2026-12-14T12:00:00+02:00",
    "2026-12-14T12:00:00+0200",
  ]) {
    assert.equal(utc(value), expected, "UTC для " + String(value));
  }

  for (const value of [null, undefined, "", "5 ч", "5h", "2026-12-14", "2026-13-40 10:00:00"]) {
    assert.equal(timestamp(value), null, "timestamp должен отвергнуть " + String(value));
    assert.equal(utc(value), "Нет данных", "utc должен отвергнуть " + String(value));
  }
});

test("ближайший сброс: короткое окно, неделя, равенство и отсутствие данных", () => {
  const reading = { short_reset_at: 1797242400, weekly_reset_at: 1797246000 };
  assert.equal(nearestReset(reading, "5 ч"), "5 ч · 14.12.2026, 10:00:00 UTC");
  assert.equal(
    nearestReset({ short_reset_at: 1797246000, weekly_reset_at: 1797242400 }, "5 ч"),
    "Неделя · 14.12.2026, 10:00:00 UTC",
  );
  assert.equal(
    nearestReset({ weekly_reset_at: 1797242400 }, "Короткое окно"),
    "Неделя · 14.12.2026, 10:00:00 UTC",
  );
  assert.equal(
    nearestReset({ short_reset_at: 1797242400, weekly_reset_at: 1797242400 }, "Короткое окно"),
    "Короткое окно · 14.12.2026, 10:00:00 UTC",
  );
  assert.equal(nearestReset({}, "5 ч"), "Нет данных");
  assert.equal(nearestReset(null, "5 ч"), "Нет данных");
});

function rowsOf(count, prefix = "row") {
  return Array.from({ length: count }, (_, i) => ({ key: prefix + "-" + i }));
}
const indexesOf = (rows) => new Map(rows.map((row, i) => [row.key, i]));

test("якорь сохраняется по ключу и смещению, а при удалении выбирается ближайшая сохранившаяся строка", () => {
  const previous = rowsOf(10);
  const at = (key) => ({ key });

  // insertion above shifts start so the anchor stays at the same offset
  const withInserted = [...rowsOf(2, "new"), ...previous];
  assert.deepEqual(
    reanchor(previous, withInserted, 4, "row-6", indexesOf(withInserted)),
    { start: 6, key: "row-6" },
  );

  // deletion above shifts start back, anchor and offset are preserved
  const withDeletedAbove = previous.slice(3);
  assert.deepEqual(
    reanchor(previous, withDeletedAbove, 5, "row-7", indexesOf(withDeletedAbove)),
    { start: 2, key: "row-7" },
  );

  // deleted anchor: next surviving row in old order is preferred
  const withoutAnchor = [at("row-0"), at("row-2"), at("row-3"), at("row-4"), at("row-5")];
  assert.deepEqual(
    reanchor(previous.slice(0, 5), withoutAnchor, 1, "row-1", indexesOf(withoutAnchor)),
    { start: 1, key: "row-2" },
  );

  // deleted anchor and next neighbour: the nearest previous row survives
  const withoutNeighbours = [at("row-0"), at("row-3"), at("row-4")];
  assert.deepEqual(
    reanchor(previous.slice(0, 5), withoutNeighbours, 1, "row-1", indexesOf(withoutNeighbours)),
    { start: 0, key: "row-0" },
  );

  // deletion with a non-zero anchor offset keeps that offset for the replacement
  const longPrevious = rowsOf(30);
  const deletedAnchor = longPrevious.filter((row) => row.key !== "row-12");
  assert.deepEqual(
    reanchor(longPrevious, deletedAnchor, 10, "row-12", indexesOf(deletedAnchor)),
    { start: 10, key: "row-13" },
  );

  // the next row is gone too: nearest surviving row respects the offset
  const deletedBoth = longPrevious.filter((row) => row.key !== "row-12" && row.key !== "row-13");
  assert.deepEqual(
    reanchor(longPrevious, deletedBoth, 10, "row-12", indexesOf(deletedBoth)),
    { start: 9, key: "row-11" },
  );

  // everything deleted: no valid anchor remains, start clamps to zero
  const empty = [];
  const emptyResult = reanchor(previous.slice(0, 2), empty, 0, "row-0", indexesOf(empty));
  assert.equal(emptyResult.start, 0);
  assert.equal(emptyResult.key, undefined);
});
