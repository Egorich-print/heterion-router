<script>
  import { getJson } from "../api.js";
  let { key } = $props();
  let snapshot = $state(null), error = $state(""), loading = $state(false), updated = $state(null), refreshKey = $state(0);
  let search = $state(""), provider = $state(""), support = $state(""), staleOnly = $state(false);
  $effect(() => {
    refreshKey;
    if (!key) return;
    let cancelled = false, inFlight = false, controller;
    async function refresh() {
      if (inFlight) return;
      inFlight = true; loading = true; controller = new AbortController();
      try {
        const [catalog, quotas, providers, connections] = await Promise.all([
          getJson("/api/providers/catalog", key, controller.signal), getJson("/api/providers/quota", key, controller.signal),
          getJson("/api/providers", key, controller.signal), getJson("/api/connections", key, controller.signal),
        ]);
        if (!cancelled) { snapshot = { catalog, quotas, providers, connections }; updated = Date.now(); error = ""; }
      } catch (e) { if (!cancelled && e.name !== "AbortError") error = e.status ? "HTTP " + e.status : "Request unavailable"; }
      finally { inFlight = false; if (!cancelled) loading = false; }
    }
    refresh(); const timer = setInterval(refresh, 60_000);
    return () => { cancelled = true; clearInterval(timer); controller?.abort(); };
  });
  function status(reason) {
    if (reason === "served") return "Listed";
    if (["not_a_chat_api", "unsupported_format", "no_web_adapter"].includes(reason)) return "Unsupported";
    if (reason === "needs_key") return "Needs key";
    if (["credits_required", "not_served", "no_connection_row", "dead_endpoint"].includes(reason)) return "Not measured";
    return "Unknown";
  }
  const labels = { available: "Available", exhausted: "Exhausted", credits_required: "Credits required", needs_key: "Needs key", unknown: "Unknown" };
  const quotaRows = $derived(snapshot?.quotas?.providers ?? []);
  const connectionName = (id) => snapshot?.connections?.connections?.find((c) => c.id === id)?.name || "Unknown";
  const providerOptions = $derived((snapshot?.catalog?.providers ?? []).map((p) => p.provider).sort());
  const models = $derived((snapshot?.catalog?.providers ?? []).flatMap((p) => (p.models ?? []).map((m) => ({ ...m, provider: p.provider, fetched_at: p.fetched_at, support: status(snapshot?.providers?.matrix?.find((x) => x.id === p.provider)?.reason) }))));
  const filtered = $derived(models.filter((m) => (!provider || m.provider === provider) && (!support || m.support === support) && (m.provider + "/" + m.id).toLowerCase().includes(search.toLowerCase())));
  const visibleQuotas = $derived(quotaRows.filter((q) => (!provider || q.provider === provider) && (!staleOnly || q.stale)));
  const unmeasured = $derived((snapshot?.connections?.connections ?? []).filter((c) => c.is_active && !quotaRows.some((q) => q.connection_id === c.id) && (!provider || c.provider === provider)));
</script>
<h1>Models &amp; Limits</h1><p class="sub">Stored catalogue and quota snapshots · no live provider requests</p>
<div class="toolbar"><button class="primary" onclick={() => refreshKey++} disabled={loading}>{loading ? "Refreshing…" : "Refresh"}</button><span class="muted">Updated {updated == null ? "Never" : new Date(updated).toLocaleString()}</span></div>
{#if error}<p class="error" role="alert">{snapshot ? "Refresh failed; showing previous snapshot: " : "Unable to load Models & Limits: "}{error}</p>{/if}
{#if snapshot?.connections?.connection_error}<p class="error" role="alert">Connections unavailable; unmeasured quota may be incomplete.</p>{/if}
<p class="notice">Paid pool state: Unknown — budget endpoint unavailable. Catalogue sync and prune preview are unavailable here; no provider requests or changes are made.</p>
<div class="toolbar"><label>Provider <select bind:value={provider}><option value="">All providers</option>{#each providerOptions as p}<option value={p}>{p}</option>{/each}</select></label><label>Model <input bind:value={search} placeholder="Search" /></label><label>Support <select bind:value={support}><option value="">All</option>{#each ["Listed", "Unsupported", "Needs key", "Not measured", "Unknown"] as s}<option value={s}>{s}</option>{/each}</select></label><label><input type="checkbox" bind:checked={staleOnly} /> Stale quota only</label></div>
<h2>Quota readings</h2><p class="muted">Separate provider, connection and window readings are never added together. Missing readings are unknown.</p>
{#if snapshot}<div class="table-wrap"><table><caption>Reported quota snapshots</caption><thead><tr><th scope="col">Provider</th><th scope="col">Connection</th><th scope="col">State</th><th scope="col">Remaining</th><th scope="col">Window</th><th scope="col">Reset</th><th scope="col">Measured</th></tr></thead><tbody>{#each visibleQuotas as q}<tr><th scope="row">{q.provider}</th><td>{connectionName(q.connection_id)}</td><td>{labels[q.state] ?? "Unknown"}{q.stale ? " · Stale" : ""}</td><td>{q.remaining_percentage == null ? "Unknown" : q.remaining_percentage + "%"}</td><td>{q.window || "Unknown"}</td><td>{q.resets_at ?? "Unknown"}</td><td>{q.measured_at ?? "Unknown"}</td></tr>{/each}{#if !staleOnly}{#each unmeasured as c}<tr><th scope="row">{c.provider}</th><td>{c.name || "Unknown"}</td><td>Unknown</td><td>Unknown</td><td>Unknown</td><td>Unknown</td><td>Unknown</td></tr>{/each}{/if}</tbody></table></div>{#if !visibleQuotas.length && (staleOnly || !unmeasured.length)}<p class="muted">No matching quota readings.</p>{/if}{:else}<p class="muted">Quota unknown.</p>{/if}
<h2>Catalogue</h2><p class="muted">Support reflects the provider matrix, not a model-level measurement. Price and task class are not published by this API.</p>
{#if snapshot}<div class="table-wrap"><table><caption>Models from stored provider catalogues</caption><thead><tr><th scope="col">Provider</th><th scope="col">Model</th><th scope="col">Context</th><th scope="col">Provider support</th><th scope="col">Price</th><th scope="col">Source / fetched at</th></tr></thead><tbody>{#each filtered as m}<tr><th scope="row">{m.provider}</th><td class="mono">{m.id}</td><td>{m.context_length == null ? "Unknown" : m.context_length.toLocaleString()}</td><td>{m.support}</td><td>Unknown</td><td>Provider catalogue · {m.fetched_at ?? "Unknown"}</td></tr>{/each}</tbody></table></div>{#if !filtered.length}<p class="muted">No matching catalogue models.</p>{/if}{:else}<p class="muted">Catalogue unknown.</p>{/if}
<style>.table-wrap{overflow-x:auto}.table-wrap table{min-width:750px}.toolbar label{display:flex;align-items:center;gap:6px} h2{margin-top:24px}</style>
