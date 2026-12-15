export const PAGE_SIZE = 25;
export const REFRESH_MS = 60_000;

const endpoints = {
  catalog: ["/api/providers/catalog", "providers"],
  matrix: ["/api/providers", "matrix"],
  accounts: ["/api/accounts/quota", "accounts"],
  quotas: ["/api/providers/quota", "providers"],
  connections: ["/api/connections", "connections"],
};

export function snapshotReader(getJson, key, publish) {
  const pending = new Map();
  return {
    async read(source) {
      if (pending.has(source)) return;
      const [path, field] = endpoints[source];
      const request = new AbortController();
      pending.set(source, request);
      publish(source, { loading: true });
      try {
        const body = await getJson(path, key, request.signal);
        if (request.signal.aborted) return;
        if (body?.connection_error) throw new Error("Хранилище подключений недоступно");
        if (!Array.isArray(body?.[field])) throw new Error("Неожиданный формат снимка");
        publish(source, { rows: body[field], updated: Date.now(), error: "", loading: false });
      } catch (error) {
        if (!request.signal.aborted) {
          const detail = error.status ? "HTTP " + error.status :
            error.message === "Хранилище подключений недоступно" || error.message === "Неожиданный формат снимка"
              ? error.message : "Не удалось прочитать ответ шлюза";
          publish(source, { error: detail, loading: false });
        }
      } finally {
        pending.delete(source);
      }
    },
    close() {
      for (const request of pending.values()) request.abort();
    },
  };
}

const utcFormat = new Intl.DateTimeFormat("ru-RU", {
  timeZone: "UTC", dateStyle: "short", timeStyle: "medium",
});
const numbers = new Intl.NumberFormat("ru-RU");

export const number = (value) => numbers.format(value);

export function percentage(value) {
  if (!Number.isFinite(value)) return "Нет замера";
  if (value > 0 && value < 1) return "<1 %";
  return number(value) + " %";
}

// Admin API uses Unix seconds for account readings and UTC SQL/ISO dates for
// catalogues and provider readings. An upstream relative reset is not a date.
export function timestamp(value) {
  if (typeof value === "number" || /^\d{10,13}$/.test(value ?? "")) {
    const epoch = Number(value);
    const ms = epoch * (Math.abs(epoch) >= 1e12 ? 1 : 1000);
    return Number.isFinite(new Date(ms).getTime()) ? ms : null;
  }
  if (typeof value !== "string" || !/^\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}/.test(value)) return null;
  const iso = value.replace(" ", "T");
  const ms = Date.parse(/(?:Z|[+-]\d{2}:?\d{2})$/i.test(iso) ? iso : iso + "Z");
  return Number.isFinite(ms) ? ms : null;
}

export function utc(value) {
  const ms = timestamp(value);
  return ms === null ? "Нет данных" : utcFormat.format(ms) + " UTC";
}

export const REASONS = {
  served: "Провайдер отвечает", needs_key: "Нужен ключ", credits_required: "Требуются средства",
  not_served: "Провайдер не обслуживается", no_connection_row: "Нет подключения",
  dead_endpoint: "Точка доступа недоступна", not_a_chat_api: "Нет API чата",
  unsupported_format: "Формат не поддерживается", no_web_adapter: "Нет веб-адаптера",
};

export const SUPPORTS = {
  listed: "В списке", unsupported: "Не поддерживается", needs_key: "Нужен ключ",
  unmeasured: "Не подтверждено", unknown: "Неизвестно",
};

export const FRESHNESS_LABELS = {
  fresh: "запись свежая",
  stale: "запись устарела",
  unknown: "свежесть неизвестна",
};

// Provider support and per-model freshness are different axes: a stale model
// was still observed as supported, so freshness never rewrites the support code.
export function supportCode(reason) {
  if (reason === "served") return "listed";
  if (["not_a_chat_api", "unsupported_format", "no_web_adapter"].includes(reason)) return "unsupported";
  if (reason === "needs_key") return reason;
  return Object.hasOwn(REASONS, reason) ? "unmeasured" : "unknown";
}

const hasValue = (value) => (typeof value === "string" && value.trim() !== "") ||
  (typeof value === "number" && Number.isFinite(value));

// Per-model as_of wins; missing/empty as_of falls back to the provider's
// fetched_at. A null pair stays null instead of inventing a date.
export function modelCatalogAt(model, provider) {
  if (hasValue(model?.as_of)) return model.as_of;
  if (hasValue(provider?.fetched_at)) return provider.fetched_at;
  return null;
}

export function modelFreshness(model) {
  const stale = model?.stale === true || model?.freshness === "stale" ||
    (typeof model?.stale_at === "string" && model.stale_at.trim() !== "");
  if (stale) return "stale";
  if (model?.freshness === "fresh") return "fresh";
  return "unknown";
}

export function modelRows(catalog, matrix) {
  const reasonsByProvider = new Map((matrix ?? []).map((entry) => [entry.id, entry.reason]));
  return (catalog ?? []).flatMap((provider) => {
    const reason = reasonsByProvider.get(provider.provider);
    const code = supportCode(reason);
    const reasonText = REASONS[reason] ?? "Нет данных о поддержке провайдера";
    return (provider.models ?? []).map((model) => {
      const freshness = modelFreshness(model);
      return {
        ...model,
        provider: provider.provider,
        key: JSON.stringify([provider.provider, model.id]),
        query: (provider.provider + "/" + model.id).toLowerCase(),
        catalogAt: modelCatalogAt(model, provider),
        stale: freshness === "stale",
        freshness,
        code,
        reasonText,
      };
    });
  });
}

export function nearestReset(reading, shortLabel) {
  const short = timestamp(reading?.short_reset_at);
  const weekly = timestamp(reading?.weekly_reset_at);
  if (short !== null && (weekly === null || short <= weekly)) return shortLabel + " · " + utc(reading.short_reset_at);
  return weekly === null ? "Нет данных" : "Неделя · " + utc(reading.weekly_reset_at);
}

export function reanchor(previous, next, start, key, indexes) {
  let oldIndex = start;
  for (let i = start; i < Math.min(start + PAGE_SIZE, previous.length); i++) {
    if (previous[i].key === key) { oldIndex = i; break; }
  }
  const offset = oldIndex - start;
  // When the anchor is removed, prefer the next surviving row in the old order.
  for (let distance = 0; distance < previous.length; distance++) {
    for (const i of distance === 0 ? [oldIndex] : [oldIndex + distance, oldIndex - distance]) {
      const candidate = previous[i]?.key;
      const index = indexes.get(candidate);
      if (index !== undefined) return { start: Math.max(0, index - offset), key: candidate };
    }
  }
  const index = Math.min(oldIndex, Math.max(0, next.length - 1));
  return { start: Math.max(0, index - offset), key: next[index]?.key };
}
