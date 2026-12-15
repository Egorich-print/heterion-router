#!/usr/bin/env node
// Deterministic synthetic fixtures for Models & Limits (D01).
//
// Node stdlib only. No files are written by the CLI: a snapshot is printed to
// stdout and --selftest prints only hashes. Every provider, connection, model,
// account and quota value below is synthetic; no credentials are represented.

import { createHash } from "node:crypto";
import path from "node:path";
import { pathToFileURL } from "node:url";

export const SEED = 20261214;
export const SIZES = Object.freeze([250, 2414, 10000]);
export const GENERATIONS = Object.freeze([1, 2]);
export const CONNECTION_COUNT = 124;

export const API_PATHS = Object.freeze({
  catalog: "/api/providers/catalog",
  quota: "/api/providers/quota",
  providers: "/api/providers",
  connections: "/api/connections",
  accountsQuota: "/api/accounts/quota",
});

const API_PATH_LIST = Object.freeze([
  API_PATHS.catalog,
  API_PATHS.quota,
  API_PATHS.providers,
  API_PATHS.connections,
  API_PATHS.accountsQuota,
]);

/** Pinned SHA-256 hashes of compact JSON for SEED (filled after first run). */
export const EXPECTED_HASHES = Object.freeze({
  "250/1": "6b71bf890c0aa80c2fc4a76d69edbb56042ff3dada3a23ab431d79c2a525b811",
  "250/2": "07c9300b1ece468062f505f5d5df144bc5e17b205f0e2b9630978dcc1cf2387f",
  "2414/1": "0faf1bc44a7130aa5496617c106af3e5aa9c236a34850cf836adc0430c0fc5f9",
  "2414/2": "22d9b2525c4a68b69a0354ab353108cdfa0bb2343d481fd5d1c20fa5a8a86cf6",
  "10000/1": "855fb645096e10f4f6a864b991bae1c78ad088fa73e642dc5962aebd5f6061de",
  "10000/2": "0d9f87d7ce8be8ed889860c91b3f63912dc9ff73fdd09cd34eb4617bf3e78c9c",
});

const BASE_NOW = "2026-12-14T10:00:00Z";
const BASE_UNIX = Math.floor(Date.parse(BASE_NOW) / 1000);

const LONG_UNICODE_ID =
  "fixture/модель-模型-模型-😀-👩‍👩‍👧‍👦-αβγδεζ-עברית-العربية-" + "e\u0301".repeat(18);
const LONG_UNICODE_ID_2 =
  "fixture/длинный-идентификатор-模型-𠀀-🧪🔬-한국어-日本語-" + "ñ\u0303".repeat(20);
const LONG_UNICODE_ID_3 =
  "fixture/ultra-long-" + "模型".repeat(18) + "-😀😃😄😁-" + "a\u0308".repeat(16);
const SHARED_MODEL_IDS = Object.freeze([
  LONG_UNICODE_ID,
  "fixture/shared/model-alpha",
  "fixture/shared/model-beta",
]);

const PROVIDERS = Object.freeze([
  { id: "fixture-alpha", label: "Fixture Alpha", auth_type: "oauth", format: "openai-responses", reason: "served", catalog: true, weight: 20, conns: 38, registryModels: 24, canAddKey: true },
  { id: "fixture-beta", label: "Fixture Beta", auth_type: "api_key", format: "openai", reason: "served", catalog: true, weight: 16, conns: 18, registryModels: 18, canAddKey: true },
  { id: "fixture-gamma", label: "Fixture Gamma", auth_type: "api_key", format: "openai", reason: "served", catalog: true, weight: 14, conns: 12, registryModels: 16, canAddKey: true },
  { id: "fixture-delta", label: "Fixture Delta", auth_type: "api_key", format: "claude", reason: "served", catalog: true, weight: 12, conns: 10, registryModels: 12, canAddKey: true },
  { id: "fixture-epsilon", label: "Fixture Epsilon", auth_type: "api_key", format: "gemini", reason: "served", catalog: true, weight: 10, conns: 8, registryModels: 10, canAddKey: true },
  { id: "fixture-zeta", label: "Fixture Zeta", auth_type: "api_key", format: "openai", reason: "served", catalog: true, weight: 9, conns: 7, registryModels: 8, canAddKey: true },
  { id: "fixture-eta", label: "Fixture Eta", auth_type: "api_key", format: "openai", reason: "needs_key", catalog: true, weight: 8, conns: 6, registryModels: 6, canAddKey: true },
  { id: "fixture-theta", label: "Fixture Theta", auth_type: "optional", format: "openai", reason: "credits_required", catalog: true, weight: 7, conns: 6, registryModels: 5, canAddKey: true },
  { id: "fixture-iota", label: "Fixture Iota", auth_type: "api_key", format: "openai", reason: "dead_endpoint", catalog: true, weight: 6, conns: 5, registryModels: 4, canAddKey: true },
  { id: "fixture-kappa", label: "Fixture Kappa", auth_type: "none", format: "openai", reason: "not_a_chat_api", catalog: true, weight: 5, conns: 4, registryModels: 3, canAddKey: false },
  { id: "fixture-lambda", label: "Fixture Lambda", auth_type: "api_key", format: "openai", reason: "unsupported_format", catalog: true, weight: 4, conns: 4, registryModels: 2, canAddKey: false },
  { id: "fixture-mu", label: "Fixture Mu", auth_type: "optional", format: "openai", reason: "unknown", catalog: true, weight: 3, conns: 3, registryModels: 2, canAddKey: true },
  { id: "fixture-nolist", label: "Fixture No Catalogue", auth_type: "api_key", format: "openai", reason: "needs_key", catalog: false, weight: 0, conns: 3, registryModels: 2, canAddKey: true },
]);

const CATALOG_WEIGHTS = Object.freeze(PROVIDERS.filter((p) => p.catalog).map((p) => p.weight));
const CONTEXT_LENGTHS = Object.freeze([4096, 8192, 16384, 32768, 65536, 131072, 200000, 262144, 1000000, 2000000]);
const QUOTA_STATES = Object.freeze(["available", "exhausted", "credits_required", "needs_key", "unknown"]);

function compare(a, b) {
  return a < b ? -1 : a > b ? 1 : 0;
}

function pad(value, width) {
  return String(value).padStart(width, "0");
}

function mulberry32(seed) {
  let a = seed >>> 0;
  return function next() {
    a = (a + 0x6d2b79f5) >>> 0;
    let t = a;
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

function mixSeed(seed, a, b = 0) {
  let h = (seed >>> 0) ^ Math.imul((a + 0x9e3779b9) >>> 0, 0x85ebca6b) ^ Math.imul((b + 0x7f4a7c15) >>> 0, 0xc2b2ae35);
  h ^= h >>> 16;
  h = Math.imul(h, 0x7feb352d);
  h ^= h >>> 15;
  h = Math.imul(h, 0x846ca68b);
  h ^= h >>> 16;
  return h >>> 0;
}

function validateSize(size) {
  if (!Number.isInteger(size) || size < 48 || size > 100000) {
    throw new RangeError("size must be an integer between 48 and 100000");
  }
}

function validateGeneration(generation) {
  if (generation !== 1 && generation !== 2) {
    throw new RangeError("generation must be 1 or 2");
  }
}

function validateSeed(seed) {
  if (!Number.isInteger(seed) || seed < 0 || seed > 0xffffffff) {
    throw new RangeError("seed must be an unsigned 32-bit integer");
  }
}

function distribute(total, minEach, weights) {
  const base = minEach * weights.length;
  if (total < base) {
    throw new RangeError(`size must be at least ${base} for ${weights.length} providers`);
  }
  const remaining = total - base;
  const weightSum = weights.reduce((sum, weight) => sum + weight, 0);
  const raw = weights.map((weight) => (remaining * weight) / weightSum);
  const counts = raw.map((value) => minEach + Math.floor(value));
  let left = total - counts.reduce((sum, count) => sum + count, 0);
  const order = raw
    .map((value, index) => ({ index, fraction: value - Math.floor(value) }))
    .sort((a, b) => b.fraction - a.fraction || a.index - b.index);
  for (let i = 0; left > 0; i += 1, left -= 1) {
    counts[order[i % order.length].index] += 1;
  }
  return counts;
}

function fetchedAtFor(providerIndex, generation = 1) {
  const seconds = BASE_UNIX - (providerIndex + 1) * 180 + (generation === 2 ? 3600 : 0);
  return new Date(seconds * 1000).toISOString().replace(".000Z", "Z");
}

function pickIndices(count, howMany, rng) {
  if (howMany > count) {
    throw new RangeError(`cannot pick ${howMany} of ${count}`);
  }
  const pool = Array.from({ length: count }, (_, index) => index);
  const picked = [];
  for (let i = 0; i < howMany; i += 1) {
    const j = i + Math.floor(rng() * (count - i));
    [pool[i], pool[j]] = [pool[j], pool[i]];
    picked.push(pool[i]);
  }
  picked.sort((a, b) => a - b);
  return picked;
}

function buildConnections() {
  const connections = [];
  const idsByProvider = new Map(PROVIDERS.map((provider) => [provider.id, []]));
  let sequence = 0;

  for (const provider of PROVIDERS) {
    for (let j = 0; j < provider.conns; j += 1) {
      sequence += 1;
      const id = `fixture-conn-${pad(sequence, 3)}`;
      const authType = provider.auth_type;
      const requiresCredential = !["none", "optional"].includes(authType);
      const isActive = sequence % 11 !== 0;
      let hasCredential;
      if (provider.id === "fixture-nolist") {
        hasCredential = false;
      } else if (authType === "none") {
        hasCredential = false;
      } else if (authType === "optional") {
        hasCredential = sequence % 2 === 0;
      } else {
        hasCredential = sequence % 9 !== 0;
      }
      if (!requiresCredential && authType === "none") {
        hasCredential = false;
      }
      const failed = sequence % 13 === 0;
      const connection = {
        id,
        provider: provider.id,
        name: `Fixture ${provider.label.replace("Fixture ", "")} Account ${pad(sequence, 3)}`,
        email: authType === "oauth" && sequence % 3 === 0 ? `fixture-${pad(sequence, 3)}@fixture.example` : null,
        auth_type: authType,
        is_active: isActive,
        priority: 100 - j,
        expires_at: sequence % 7 === 0 ? "2027-01-15T00:00:00Z" : null,
        test_status: failed ? "synthetic_failed" : sequence % 5 === 0 ? "ok" : null,
        last_error: failed ? "synthetic fixture error (no upstream call)" : null,
        has_credential: hasCredential,
        has_proxy: sequence % 17 === 0,
        proxy_enabled: true,
        proxy: null,
        servable: provider.reason === "served",
      };
      if (sequence % 23 === 0) delete connection.expires_at;
      if (sequence % 29 === 0) delete connection.test_status;
      if (sequence % 31 === 0) delete connection.last_error;
      if (sequence % 37 === 0) delete connection.servable;
      if (sequence % 41 === 0) connection.name = null;
      if (sequence % 43 === 0 && authType === "none") connection.auth_type = null;
      connections.push(connection);
      idsByProvider.get(provider.id).push(id);
    }
  }

  connections.sort(
    (a, b) =>
      Number(b.is_active) - Number(a.is_active) ||
      compare(a.provider, b.provider) ||
      b.priority - a.priority ||
      compare(a.id, b.id),
  );
  return { connections, idsByProvider };
}

function buildProviderEndpoints() {
  const matrix = PROVIDERS.map((provider, index) => {
    const entry = {
      id: provider.id,
      name: provider.label,
      auth_type: provider.auth_type,
      format: provider.format,
      needs_key: !["none", "optional"].includes(provider.auth_type),
      base_url: `https://${provider.id}.invalid/v1`,
      models: provider.registryModels,
      served: provider.reason === "served",
      reason: provider.reason,
      can_add_key: provider.canAddKey,
      last_probe: null,
    };
    if (index === 4) {
      delete entry.last_probe;
    } else if (index === 9 || index === 10) {
      entry.last_probe = {
        url: `https://${provider.id}.invalid/v1/models`,
        status: index === 9 ? 200 : 400,
        reason: provider.reason,
        body: "synthetic fixture probe excerpt",
        at: "2026-12-14T09:45:00Z",
      };
    }
    return entry;
  });
  return {
    providers: matrix.filter((entry) => entry.can_add_key),
    matrix,
  };
}

function buildCatalogBase(size, seed, idsByProvider) {
  const rng = mulberry32(mixSeed(seed, size, 1));
  const counts = distribute(size, 4, CATALOG_WEIGHTS);
  const catalogProviders = [];
  let catalogIndex = 0;
  let ordinal = 0;

  for (let providerIndex = 0; providerIndex < PROVIDERS.length; providerIndex += 1) {
    const provider = PROVIDERS[providerIndex];
    if (!provider.catalog) continue;
    const connectionIds = idsByProvider.get(provider.id);
    const models = [];
    for (let k = 0; k < counts[catalogIndex]; k += 1) {
      let id;
      if (k < SHARED_MODEL_IDS.length && catalogIndex <= 1) {
        id = SHARED_MODEL_IDS[k];
      } else if (k === 0 && catalogIndex === 2) {
        id = LONG_UNICODE_ID_2;
      } else if (k === 0 && catalogIndex === 3) {
        id = LONG_UNICODE_ID_3;
      } else {
        id = `fixture/${provider.id}/model-${pad(k, 5)}`;
      }
      const contextRoll = rng();
      const stale = rng() < 0.06;
      const supported = !stale && rng() < 0.95;
      const misses = stale ? 2 + Math.floor(rng() * 2) : 0;
      const observed = supported || stale;
      const model = { id };
      if (ordinal % 37 !== 5) {
        model.context_length =
          contextRoll < 0.12
            ? null
            : CONTEXT_LENGTHS[Math.floor(rng() * CONTEXT_LENGTHS.length)];
      }
      if (ordinal % 53 !== 7) {
        model.connection_id = connectionIds[Math.floor(rng() * connectionIds.length)];
      }
      model.support = supported ? "supported" : "unknown";
      model.freshness = stale ? "stale" : supported ? "fresh" : "unknown";
      model.source = null;
      model.as_of = fetchedAtFor(providerIndex, 1);
      model.last_seen = observed ? BASE_UNIX - 3600 - Math.floor(rng() * 7200) : null;
      model.stale_at = stale ? "2026-12-12T10:00:00Z" : null;
      model.misses = misses;
      model.admitted = supported;
      model.admission = !observed ? "unknown" : supported ? "admitted_to_auto" : "excluded_from_auto";
      model.reason = misses >= 2 ? "two_consecutive_misses" : null;
      models.push(model);
      ordinal += 1;
    }
    const entry = {
      provider: provider.id,
      count: models.length,
      fetched_at: fetchedAtFor(providerIndex, 1),
      models,
    };
    if (catalogIndex === 5) delete entry.fetched_at;
    if (catalogIndex === 8) delete entry.count;
    catalogProviders.push(entry);
    catalogIndex += 1;
  }
  return { providers: catalogProviders };
}

function quotaDetail(state, sequence) {
  if (sequence % 5 === 0) return null;
  const message =
    state === "exhausted"
      ? "synthetic fixture limit reached"
      : state === "needs_key"
        ? "synthetic fixture key required"
        : "synthetic fixture reading";
  return JSON.stringify({ state, detail: JSON.stringify({ message }) });
}

function buildProviderQuota(connections, seed) {
  const rng = mulberry32(mixSeed(seed, 0x51, 0x71));
  const measuredProviders = new Set([
    "fixture-alpha",
    "fixture-beta",
    "fixture-gamma",
    "fixture-delta",
    "fixture-epsilon",
    "fixture-eta",
  ]);
  const readings = [];
  let sequence = 0;

  for (const connection of connections) {
    sequence += 1;
    if (!measuredProviders.has(connection.provider)) continue;
    if (!connection.is_active && sequence % 3 !== 0) continue;
    if (sequence % 13 === 0) continue;
    const windows = sequence % 4 === 1 || sequence % 7 === 0 ? ["rate_limit", "daily"] : ["rate_limit"];
    for (let windowIndex = 0; windowIndex < windows.length; windowIndex += 1) {
      const stateRoll = rng();
      const state =
        stateRoll < 0.58
          ? "available"
          : stateRoll < 0.72
            ? "exhausted"
            : stateRoll < 0.82
              ? "credits_required"
              : stateRoll < 0.9
                ? "needs_key"
                : "unknown";
      let remaining = null;
      if (state === "available") {
        const roll = rng();
        if (roll < 0.08) remaining = 0;
        else if (roll < 0.16) remaining = 100;
        else remaining = Math.round(rng() * 1000) / 10;
      } else if (state === "exhausted") {
        remaining = rng() < 0.5 ? 0 : null;
      }
      const stale = rng() < 0.1;
      const minute = 10 + (sequence % 40);
      const measuredAt = stale
        ? "2026-12-12 08:15:00"
        : `2026-12-14 09:${pad(minute, 2)}:00`;
      const resetsAt =
        state === "available" || state === "exhausted"
          ? `2026-12-14T${pad(11 + (sequence % 12), 2)}:${pad((sequence * 7 + windowIndex * 13) % 60, 2)}:00Z`
          : null;
      const reading = {
        provider: connection.provider,
        connection_id: connection.id,
        window: windows[windowIndex],
        state,
        remaining_percentage: remaining,
        exhausted: state === "exhausted",
        resets_at: resetsAt,
        detail: quotaDetail(state, sequence),
        measured_at: measuredAt,
        stale,
      };
      if (sequence % 19 === 0) delete reading.resets_at;
      if (sequence % 23 === 0) delete reading.detail;
      if (sequence % 29 === 0) delete reading.measured_at;
      readings.push(reading);
    }
  }
  return { providers: readings };
}

function buildAccountQuota(connections, seed) {
  const rng = mulberry32(mixSeed(seed, 0xa11, 0x57));
  const providerById = new Map(PROVIDERS.map((provider) => [provider.id, provider]));
  const accounts = [];
  let alphaIndex = 0;

  for (const connection of connections) {
    const provider = providerById.get(connection.provider);
    const credentialRequired = !["none", "optional"].includes(provider.auth_type);
    const needsKey = credentialRequired && !connection.has_credential;
    let status;
    let reading = null;

    if (!connection.is_active) {
      status = "disabled";
    } else if (needsKey) {
      status = "needs_key";
    } else if (connection.provider === "fixture-alpha") {
      alphaIndex += 1;
      const roll = rng();
      if (roll < 0.16) {
        status = "unknown";
      } else {
        const stale = roll > 0.78;
        const shape = alphaIndex % 4;
        let weekly = shape === 2 ? null : Math.round(rng() * 1000) / 10;
        let short = shape === 1 ? null : Math.round(rng() * 1000) / 10;
        if (alphaIndex === 1) {
          short = 0;
          weekly = 42;
        } else if (alphaIndex === 2) {
          short = 61;
          weekly = 90;
        } else if (alphaIndex === 3) {
          short = null;
          weekly = 18;
        } else if (alphaIndex === 4) {
          short = 0.4;
          weekly = 100;
        }
        if (weekly == null && short == null) weekly = 50;
        reading = {
          weekly_remaining_pct: weekly,
          short_remaining_pct: short,
          weekly_reset_at: BASE_UNIX + 3600 + alphaIndex * 1800,
          short_reset_at: BASE_UNIX + 1800 + alphaIndex * 600,
          checked_at: BASE_UNIX - (stale ? 90000 : 300 + (alphaIndex % 5) * 30),
        };
        status = stale ? "stale" : "fresh";
      }
    } else {
      status = "unsupported";
    }
    accounts.push({
      connection_id: connection.id,
      provider: connection.provider,
      is_active: connection.is_active,
      status,
      reading,
    });
  }
  return { accounts, connection_error: null };
}

function applySecondGeneration(api, size, seed, idsByProvider) {
  const rng = mulberry32(mixSeed(seed, size, 0x0202));
  const catalogProviders = api[API_PATHS.catalog].providers;
  const refs = [];
  for (const provider of catalogProviders) {
    for (const model of provider.models) {
      refs.push({
        provider: provider.provider,
        id: model.id,
        key: `${provider.provider}\u0000${model.id}`,
        model,
        parent: provider,
      });
    }
  }
  refs.sort((a, b) => compare(a.provider, b.provider) || compare(a.id, b.id));
  const cursor = Math.floor(size / 2);
  const removedTarget = Math.max(2, Math.round(size * 0.005));
  const changedTarget = Math.max(1, Math.round(size * 0.01));

  const removalCandidates = refs
    .slice(0, cursor)
    .filter((ref) => !SHARED_MODEL_IDS.includes(ref.id));
  const removedRefs = pickIndices(removalCandidates.length, removedTarget, rng).map(
    (index) => removalCandidates[index],
  );
  const removedKeys = new Set(removedRefs.map((ref) => ref.key));
  for (const ref of removedRefs) {
    const index = ref.parent.models.indexOf(ref.model);
    ref.parent.models.splice(index, 1);
  }

  const remaining = refs.filter((ref) => !removedKeys.has(ref.key));
  const changeCandidates = remaining.filter((ref) => !SHARED_MODEL_IDS.includes(ref.id));
  const changedRefs = pickIndices(changeCandidates.length, changedTarget, rng).map(
    (index) => changeCandidates[index],
  );
  for (const ref of changedRefs) {
    const model = ref.model;
    const old = model.context_length;
    let next;
    if (old == null) next = 65536;
    else next = old >= 1000000 ? 32768 : old + 8192;
    if (next === old) next = 16384;
    model.context_length = next;
  }

  const targetProvider = catalogProviders.find((provider) => provider.provider === "fixture-alpha");
  const connectionIds = idsByProvider.get("fixture-alpha");
  for (let k = 0; k < removedTarget; k += 1) {
    targetProvider.models.push({
      id: `fixture/added-g2/${pad(k + 1, 4)}`,
      context_length: [32768, 131072, 200000, 8192][k % 4],
      connection_id: connectionIds[k % connectionIds.length],
      support: "supported",
      freshness: "fresh",
      source: null,
      as_of: fetchedAtFor(0, 2),
      last_seen: BASE_UNIX + 3600,
      stale_at: null,
      misses: 0,
      admitted: true,
      admission: "admitted_to_auto",
      reason: null,
    });
  }

  catalogProviders.forEach((provider, index) => {
    if (Object.prototype.hasOwnProperty.call(provider, "count")) {
      provider.count = provider.models.length;
    }
    if (Object.prototype.hasOwnProperty.call(provider, "fetched_at")) {
      provider.fetched_at = fetchedAtFor(index, 2);
    }
  });
  return { cursor, removedCount: removedTarget, changedCount: changedTarget, addedCount: removedTarget };
}

/**
 * Build one deterministic synthetic API snapshot keyed by API path.
 * @param {number} size model count (250, 2414 and 10000 are the fixture sizes)
 * @param {1|2} generation snapshot generation (2 applies the 1% delta)
 * @param {number} seed unsigned 32-bit seed
 */
export function generateSnapshot(size, generation = 1, seed = SEED) {
  validateSize(size);
  validateGeneration(generation);
  validateSeed(seed);
  const { connections, idsByProvider } = buildConnections();
  const api = {
    [API_PATHS.catalog]: buildCatalogBase(size, seed, idsByProvider),
    [API_PATHS.quota]: buildProviderQuota(connections, seed),
    [API_PATHS.providers]: buildProviderEndpoints(),
    [API_PATHS.connections]: { connections },
    [API_PATHS.accountsQuota]: buildAccountQuota(connections, seed),
  };
  if (generation === 2) {
    applySecondGeneration(api, size, seed, idsByProvider);
  }
  return api;
}

export function sha256Hex(value) {
  const text = typeof value === "string" ? value : JSON.stringify(value);
  return createHash("sha256").update(text).digest("hex");
}

function flattenCatalog(snapshot) {
  const rows = [];
  const catalog = snapshot[API_PATHS.catalog];
  if (!catalog || !Array.isArray(catalog.providers)) return rows;
  for (const provider of catalog.providers) {
    for (const model of provider.models || []) {
      rows.push({ provider: provider.provider, id: model.id, key: `${provider.provider}\u0000${model.id}`, model });
    }
  }
  return rows;
}

function sortedDisplayRows(snapshot) {
  return flattenCatalog(snapshot).sort(
    (a, b) => compare(a.provider, b.provider) || compare(a.id, b.id),
  );
}

function checkSecrets(value, path, errors) {
  if (value == null) return;
  if (Array.isArray(value)) {
    value.forEach((item, index) => checkSecrets(item, `${path}[${index}]`, errors));
    return;
  }
  if (typeof value === "object") {
    for (const [key, nested] of Object.entries(value)) {
      if (/^(api_?key|access_?token|refresh_?token|authorization|secret|password|bearer|private_?key)$/i.test(key)) {
        errors.push(`secret-shaped property at ${path}.${key}`);
      }
      checkSecrets(nested, `${path}.${key}`, errors);
    }
    return;
  }
  if (typeof value === "string") {
    if (/(Bearer\s+[A-Za-z0-9._~-]+|enc:v1:|\bsk-[A-Za-z0-9]{8,}|\bghp_[A-Za-z0-9]{8,}|\bAIza[0-9A-Za-z_-]{8,}|xoxb-)/.test(value)) {
      errors.push(`secret-shaped value at ${path}`);
    }
  }
}

function validateSnapshot(snapshot, size, generation, seed) {
  const errors = [];
  const keys = Object.keys(snapshot);
  if (keys.length !== API_PATH_LIST.length || API_PATH_LIST.some((path) => !Object.prototype.hasOwnProperty.call(snapshot, path))) {
    errors.push(`API path keys mismatch: got [${keys.join(", ")}]`);
  }
  checkSecrets(snapshot, "$", errors);

  const catalog = snapshot[API_PATHS.catalog];
  const connections = snapshot[API_PATHS.connections]?.connections || [];
  const providerDoc = snapshot[API_PATHS.providers];
  const quota = snapshot[API_PATHS.quota]?.providers || [];
  const accountsDoc = snapshot[API_PATHS.accountsQuota];

  if (!catalog || !Array.isArray(catalog.providers)) {
    errors.push("catalog.providers missing");
  } else {
    const rows = flattenCatalog(snapshot);
    if (rows.length !== size) errors.push(`expected ${size} catalog models, got ${rows.length}`);
    const identities = new Set();
    const idProviders = new Map();
    let missingContext = 0;
    let missingConnection = 0;
    let longUnicode = 0;
    for (const provider of catalog.providers) {
      if (!Array.isArray(provider.models)) {
        errors.push(`catalog provider ${provider.provider} has no models array`);
        continue;
      }
      if (Object.prototype.hasOwnProperty.call(provider, "count") && provider.count !== provider.models.length) {
        errors.push(`provider ${provider.provider} count ${provider.count} != models.length ${provider.models.length}`);
      }
      if (!Object.prototype.hasOwnProperty.call(provider, "fetched_at")) missingContext += 0;
      for (const model of provider.models) {
        if (typeof model.id !== "string" || model.id.length === 0) {
          errors.push(`empty model id under ${provider.provider}`);
        }
        const key = `${provider.provider}\u0000${model.id}`;
        if (identities.has(key)) errors.push(`duplicate model identity ${key}`);
        identities.add(key);
        if (!idProviders.has(model.id)) idProviders.set(model.id, new Set());
        idProviders.get(model.id).add(provider.provider);
        if (!Object.prototype.hasOwnProperty.call(model, "context_length")) missingContext += 1;
        else if (model.context_length !== null && !(Number.isInteger(model.context_length) && model.context_length > 0)) {
          errors.push(`bad context_length on ${key}`);
        }
        if (!Object.prototype.hasOwnProperty.call(model, "connection_id")) missingConnection += 1;
        if (Array.from(model.id).length >= 80 && /[^\x00-\x7f]/.test(model.id)) longUnicode += 1;
      }
    }
    if (missingContext === 0) errors.push("fixture has no missing context_length field");
    if (missingConnection === 0) errors.push("fixture has no missing connection_id field");
    if (longUnicode < 2) errors.push(`expected long Unicode ids, got ${longUnicode}`);
    let sharedIds = 0;
    for (const [id, providers] of idProviders) {
      if (providers.size >= 2) sharedIds += 1;
      if (id === LONG_UNICODE_ID && !(providers.has("fixture-alpha") && providers.has("fixture-beta"))) {
        errors.push("shared long Unicode id is missing from both alpha and beta");
      }
    }
    if (sharedIds < SHARED_MODEL_IDS.length) errors.push(`expected shared ids across providers, got ${sharedIds}`);
    const catalogIds = new Set(catalog.providers.map((provider) => provider.provider));
    if (catalogIds.has("fixture-nolist")) errors.push("fixture-nolist must not publish a catalogue");
    if (!catalog.providers.some((provider) => !Object.prototype.hasOwnProperty.call(provider, "fetched_at"))) {
      errors.push("fixture has no missing catalog fetched_at");
    }
  }

  if (connections.length !== CONNECTION_COUNT) {
    errors.push(`expected ${CONNECTION_COUNT} connections, got ${connections.length}`);
  }
  if (!providerDoc || !Array.isArray(providerDoc.providers) || !Array.isArray(providerDoc.matrix)) {
    errors.push("providers document malformed");
  } else {
    const catalogIds = new Set((catalog?.providers || []).map((provider) => provider.provider));
    const matrixIds = new Set(providerDoc.matrix.map((entry) => entry.id));
    if (matrixIds.size !== providerDoc.matrix.length) errors.push("duplicate matrix provider ids");
    const withoutCatalog = providerDoc.matrix.filter((entry) => !catalogIds.has(entry.id));
    if (withoutCatalog.length < 1 || !withoutCatalog.some((entry) => entry.id === "fixture-nolist")) {
      errors.push("provider without catalogue is missing from matrix");
    }
    if (providerDoc.providers.length === 0) errors.push("providers list is empty");
    for (const entry of providerDoc.matrix) {
      if (entry.last_probe != null && (typeof entry.last_probe !== "object" || typeof entry.last_probe.url !== "string")) {
        errors.push(`bad last_probe for ${entry.id}`);
      }
    }
    if (!providerDoc.matrix.some((entry) => !Object.prototype.hasOwnProperty.call(entry, "last_probe"))) {
      errors.push("fixture has no missing matrix last_probe");
    }
  }

  const connectionIds = new Set();
  for (const connection of connections) {
    if (!/^fixture-conn-\d{3}$/.test(connection.id)) errors.push(`non-synthetic connection id ${connection.id}`);
    if (connectionIds.has(connection.id)) errors.push(`duplicate connection ${connection.id}`);
    connectionIds.add(connection.id);
    if (typeof connection.provider !== "string" || !connection.provider.startsWith("fixture-")) {
      errors.push(`non-synthetic provider on ${connection.id}`);
    }
    if (connection.email != null && !/@fixture\.example$/.test(connection.email)) {
      errors.push(`non-synthetic email on ${connection.id}`);
    }
    if (connection.name != null && !/^Fixture /.test(connection.name)) {
      errors.push(`non-synthetic connection name on ${connection.id}`);
    }
  }
  if (!connections.some((connection) => connection.name === null)) errors.push("fixture has no null connection name");
  if (!connections.some((connection) => !Object.prototype.hasOwnProperty.call(connection, "test_status"))) {
    errors.push("fixture has no missing connection test_status");
  }

  if (!Array.isArray(quota) || quota.length === 0) {
    errors.push("provider quota is empty");
  } else {
    const states = new Set();
    const perConnectionWindows = new Map();
    let staleCount = 0;
    let zero = 0;
    let hundred = 0;
    let fraction = 0;
    for (const reading of quota) {
      if (!connectionIds.has(reading.connection_id)) errors.push(`quota references unknown connection ${reading.connection_id}`);
      states.add(reading.state);
      if (!QUOTA_STATES.includes(reading.state)) errors.push(`bad quota state ${reading.state}`);
      if (reading.remaining_percentage != null) {
        if (typeof reading.remaining_percentage !== "number" || reading.remaining_percentage < 0 || reading.remaining_percentage > 100) {
          errors.push(`bad remaining_percentage on ${reading.connection_id}`);
        }
        if (reading.remaining_percentage === 0) zero += 1;
        if (reading.remaining_percentage === 100) hundred += 1;
        if (reading.remaining_percentage % 1 !== 0) fraction += 1;
      }
      if (reading.stale) staleCount += 1;
      if (!perConnectionWindows.has(reading.connection_id)) perConnectionWindows.set(reading.connection_id, new Set());
      perConnectionWindows.get(reading.connection_id).add(reading.window ?? "");
    }
    for (const state of QUOTA_STATES) {
      if (!states.has(state)) errors.push(`quota fixture misses state ${state}`);
    }
    if (staleCount === 0) errors.push("quota fixture has no stale reading");
    if (zero === 0 || hundred === 0 || fraction === 0) errors.push("quota fixture misses 0/100/fractional percentage");
    if (![...perConnectionWindows.values()].some((windows) => windows.size >= 2)) {
      errors.push("quota fixture has no connection with two windows");
    }
    if (!quota.some((reading) => !Object.prototype.hasOwnProperty.call(reading, "resets_at"))) {
      errors.push("quota fixture has no missing resets_at");
    }
    if (!quota.some((reading) => reading.remaining_percentage == null)) {
      errors.push("quota fixture has no null remaining_percentage");
    }
  }

  if (!accountsDoc || !Array.isArray(accountsDoc.accounts)) {
    errors.push("accounts quota malformed");
  } else {
    if (accountsDoc.connection_error !== null) errors.push("accounts quota connection_error must be null");
    if (accountsDoc.accounts.length !== connections.length) {
      errors.push(`accounts quota has ${accountsDoc.accounts.length} rows, expected ${connections.length}`);
    }
    const statuses = new Set();
    let bothWindows = 0;
    let oneWindowMissing = 0;
    for (const account of accountsDoc.accounts) {
      if (!connectionIds.has(account.connection_id)) errors.push(`account quota references unknown connection ${account.connection_id}`);
      statuses.add(account.status);
      if (account.reading) {
        const weekly = account.reading.weekly_remaining_pct;
        const short = account.reading.short_remaining_pct;
        if (weekly != null && short != null) bothWindows += 1;
        if ((weekly == null) !== (short == null)) oneWindowMissing += 1;
        if (weekly == null && short == null) errors.push(`empty reading on ${account.connection_id}`);
        if (!Number.isInteger(account.reading.checked_at) || account.reading.checked_at < 0) {
          errors.push(`bad checked_at on ${account.connection_id}`);
        }
      }
    }
    for (const status of ["fresh", "stale", "disabled", "needs_key", "unknown", "unsupported"]) {
      if (!statuses.has(status)) errors.push(`accounts quota misses status ${status}`);
    }
    if (bothWindows === 0) errors.push("accounts quota has no account with two windows");
    if (oneWindowMissing === 0) errors.push("accounts quota has no account with one missing window");
  }

  return errors;
}

function validateDelta(gen1, gen2, size) {
  const errors = [];
  const rows1 = flattenCatalog(gen1);
  const rows2 = flattenCatalog(gen2);
  if (rows1.length !== size || rows2.length !== size) {
    errors.push(`generation model counts differ: ${rows1.length} / ${rows2.length}`);
  }
  const map1 = new Map(rows1.map((row) => [row.key, row]));
  const map2 = new Map(rows2.map((row) => [row.key, row]));
  const display1 = new Map(sortedDisplayRows(gen1).map((row, index) => [row.key, index]));
  const display2 = new Map(sortedDisplayRows(gen2).map((row, index) => [row.key, index]));
  const removed = [...map1.keys()].filter((key) => !map2.has(key));
  const added = [...map2.keys()].filter((key) => !map1.has(key));
  let changed = 0;
  for (const [key, row] of map1) {
    if (!map2.has(key)) continue;
    if (JSON.stringify(row.model) !== JSON.stringify(map2.get(key).model)) changed += 1;
  }
  const removedTarget = Math.max(2, Math.round(size * 0.005));
  const changedTarget = Math.max(1, Math.round(size * 0.01));
  const cursor = Math.floor(size / 2);
  if (removed.length !== removedTarget) errors.push(`removed ${removed.length}, expected ${removedTarget}`);
  if (added.length !== removedTarget) errors.push(`added ${added.length}, expected ${removedTarget}`);
  if (changed !== changedTarget) errors.push(`changed ${changed}, expected ${changedTarget}`);
  for (const key of removed) {
    const index = display1.get(key);
    if (index == null || index >= cursor) errors.push(`removed row not above cursor: ${key} at ${index}`);
  }
  for (const key of added) {
    const index = display2.get(key);
    if (index == null || index >= cursor) errors.push(`added row not above cursor: ${key} at ${index}`);
    if (!map2.get(key).id.startsWith("fixture/added-g2/")) errors.push(`added id unexpected: ${map2.get(key).id}`);
  }
  for (const path of [API_PATHS.quota, API_PATHS.providers, API_PATHS.connections, API_PATHS.accountsQuota]) {
    if (JSON.stringify(gen1[path]) !== JSON.stringify(gen2[path])) {
      errors.push(`generation 2 unexpectedly changed ${path}`);
    }
  }
  const sharedStill = map2.has(`fixture-alpha\u0000${LONG_UNICODE_ID}`) && map2.has(`fixture-beta\u0000${LONG_UNICODE_ID}`);
  if (!sharedStill) errors.push("shared long Unicode id lost in generation 2");
  return { errors, removed: removed.length, added: added.length, changed };
}

/**
 * Validate one size/generation pair against all fixture invariants.
 * Returns { ok, errors, stats }.
 */
export function verifySnapshot(size, generation = 1, seed = SEED) {
  validateSize(size);
  validateGeneration(generation);
  validateSeed(seed);
  const snapshot = generateSnapshot(size, generation, seed);
  const errors = validateSnapshot(snapshot, size, generation, seed);
  const rows = flattenCatalog(snapshot);
  const stats = {
    size,
    generation,
    seed,
    models: rows.length,
    connections: snapshot[API_PATHS.connections].connections.length,
    catalogProviders: snapshot[API_PATHS.catalog].providers.length,
    matrixProviders: snapshot[API_PATHS.providers].matrix.length,
    quotaReadings: snapshot[API_PATHS.quota].providers.length,
    accountRows: snapshot[API_PATHS.accountsQuota].accounts.length,
    bytes: Buffer.byteLength(JSON.stringify(snapshot)),
    sha256: sha256Hex(snapshot),
  };
  return { ok: errors.length === 0, errors, stats };
}

/**
 * Run invariant checks for all sizes and both generations and return hashes
 * and stats. With the default seed the hashes are compared to EXPECTED_HASHES.
 */
export function selftest(seed = SEED) {
  validateSeed(seed);
  const errors = [];
  const results = [];
  for (const size of SIZES) {
    const gen1 = generateSnapshot(size, 1, seed);
    const gen2 = generateSnapshot(size, 2, seed);
    const json1 = JSON.stringify(gen1);
    const json2 = JSON.stringify(gen2);
    const hash1 = sha256Hex(json1);
    const hash2 = sha256Hex(json2);
    const check1 = validateSnapshot(gen1, size, 1, seed);
    const check2 = validateSnapshot(gen2, size, 2, seed);
    const delta = validateDelta(gen1, gen2, size);
    errors.push(...check1.map((message) => `${size}/1: ${message}`));
    errors.push(...check2.map((message) => `${size}/2: ${message}`));
    errors.push(...delta.errors.map((message) => `${size}/2: ${message}`));
    for (const [generation, hash] of [[1, hash1], [2, hash2]]) {
      if (seed === SEED) {
        const expected = EXPECTED_HASHES[`${size}/${generation}`];
        if (!expected) errors.push(`${size}/${generation}: pinned hash missing`);
        else if (expected !== hash) errors.push(`${size}/${generation}: pinned hash mismatch: expected ${expected}, got ${hash}`);
      }
    }
    const base = (generation, snapshot, json, hash) => ({
      size,
      generation,
      seed,
      hash,
      bytes: Buffer.byteLength(json),
      models: flattenCatalog(snapshot).length,
      connections: snapshot[API_PATHS.connections].connections.length,
      catalogProviders: snapshot[API_PATHS.catalog].providers.length,
      matrixProviders: snapshot[API_PATHS.providers].matrix.length,
      quotaReadings: snapshot[API_PATHS.quota].providers.length,
      accountRows: snapshot[API_PATHS.accountsQuota].accounts.length,
    });
    const stat1 = base(1, gen1, json1, hash1);
    const stat2 = base(2, gen2, json2, hash2);
    stat2.removed = delta.removed;
    stat2.added = delta.added;
    stat2.changed = delta.changed;
    results.push(stat1, stat2);
  }
  return { ok: errors.length === 0, errors, seed, results };
}

function parseArgs(argv) {
  const options = { size: 2414, generation: 1, seed: SEED, selftest: false, help: false };
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--selftest" || arg === "--hashes") {
      options.selftest = true;
    } else if (arg === "--help" || arg === "-h") {
      options.help = true;
    } else if (arg === "--size" || arg === "--generation" || arg === "--seed") {
      const value = argv[i + 1];
      if (value == null) throw new Error(`missing value for ${arg}`);
      i += 1;
      if (arg === "--size") {
        if (!/^\d+$/.test(value)) throw new Error("--size must be an integer");
        options.size = Number(value);
      } else if (arg === "--generation") {
        if (!/^[12]$/.test(value)) throw new Error("--generation must be 1 or 2");
        options.generation = Number(value);
      } else {
        if (!/^\d+$/.test(value)) throw new Error("--seed must be an unsigned 32-bit integer");
        options.seed = Number(value);
      }
    } else {
      throw new Error(`unknown argument ${arg}`);
    }
  }
  return options;
}

function usage() {
  return [
    "Usage:",
    "  node desktop/shared-fixtures/normal-catalog.mjs --size <250|2414|10000> --generation <1|2> [--seed <u32>]",
    "  node desktop/shared-fixtures/normal-catalog.mjs --selftest [--seed <u32>]",
    "",
    "A snapshot is compact JSON printed to stdout keyed by API paths:",
    `  ${API_PATH_LIST.join("\n  ")}`,
    "No files are written. --selftest validates all sizes/generations and prints hashes only.",
  ].join("\n");
}

function main() {
  let options;
  try {
    options = parseArgs(process.argv.slice(2));
    if (options.help) {
      process.stdout.write(`${usage()}\n`);
      return;
    }
    if (options.selftest) {
      const report = selftest(options.seed);
      if (!report.ok) {
        for (const error of report.errors) process.stderr.write(`selftest: ${error}\n`);
        process.exitCode = 1;
        return;
      }
      for (const result of report.results) {
        process.stdout.write(`${result.seed}\t${result.size}\t${result.generation}\t${result.hash}\n`);
      }
      return;
    }
    if (!SIZES.includes(options.size)) {
      throw new Error(`--size must be one of ${SIZES.join(", ")}`);
    }
    const snapshot = generateSnapshot(options.size, options.generation, options.seed);
    process.stdout.write(`${JSON.stringify(snapshot)}\n`);
  } catch (error) {
    process.stderr.write(`normal-catalog: ${error.message}\n`);
    if (!options) process.stderr.write(`${usage()}\n`);
    process.exitCode = options ? 1 : 2;
  }
}

const isCli = process.argv[1] && pathToFileURL(path.resolve(process.argv[1])).href === import.meta.url;
if (isCli) main();

export default generateSnapshot;
