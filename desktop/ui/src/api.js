const KEY_STORAGE = "heterion_router_key";

export function loadKey() {
  try {
    return localStorage.getItem(KEY_STORAGE) ?? "";
  } catch {
    return "";
  }
}

export function saveKey(value) {
  try {
    if (value) localStorage.setItem(KEY_STORAGE, value);
    else localStorage.removeItem(KEY_STORAGE);
  } catch {
    /* private mode: the key lives for this session only */
  }
}

/** Gateway base URL.
 *
 * Same origin by default (the gateway serves this bundle itself). Inside the
 * Tauri shell there is no same origin — the shell injects its sidecar URL as
 * `window.__HETERION_ROUTER_GATEWAY_URL__` (legacy
 * `window.__OMNIROUTE_GATEWAY_URL__` still honored) before any bundle code runs.
 * Precedence: build-time `VITE_GATEWAY_URL`, manual `heterion_router_gateway_url`
 * in localStorage (for custom ports or remote gateways), the injected
 * sidecar URL, Tauri loopback default, same origin.
 */
export function apiBase() {
  const built = import.meta.env.VITE_GATEWAY_URL;
  if (built) return built.replace(/\/$/, "");
  try {
    const override = localStorage.getItem("heterion_router_gateway_url");
    if (override && override.trim()) return override.trim().replace(/\/$/, "");
  } catch {
    /* private mode: no overrides */
  }
  if (typeof window !== "undefined") {
    const injected =
      window.__HETERION_ROUTER_GATEWAY_URL__ ?? window.__OMNIROUTE_GATEWAY_URL__;
    if (injected) return String(injected).replace(/\/$/, "");
  }
  if (typeof window !== "undefined" && window.__TAURI_INTERNALS__) {
    return "http://127.0.0.1:20128";
  }
  return "";
}

export class ApiError extends Error {
  constructor(status, message) {
    super(message);
    this.status = status;
  }
}

async function request(path, key, init = {}) {
  const headers = { ...(init.headers ?? {}) };
  if (key) headers.authorization = `Bearer ${key}`;
  const res = await fetch(`${apiBase()}${path}`, { ...init, headers });
  if (!res.ok) {
    if (res.status === 401 && key && typeof window !== "undefined") window.dispatchEvent(new CustomEvent("heterion-session-expired", { detail: key }));
    let detail = "";
    try {
      detail = await res.text();
    } catch {
      /* body already consumed */
    }
    throw new ApiError(res.status, detail.slice(0, 240) || `HTTP ${res.status}`);
  }
  return res.json();
}

export const getJson = (path, key, signal) => request(path, key, signal ? { signal } : {});

export const postJson = (path, key, body) =>
  request(path, key, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(body),
  });

export const patchJson = (path, key, body) =>
  request(path, key, {
    method: "PATCH",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(body),
  });
