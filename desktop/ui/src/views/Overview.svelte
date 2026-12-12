<script>
  import { getJson } from "../api.js";
  let { key, onUsage = () => {}, onModelsLimits = () => {} } = $props();
  let overview = $state(null), series = $state(null), quotas = $state(null);
  let error = $state(""), updatedAt = $state(null), loading = $state(false), refreshKey = $state(0);
  $effect(() => {
    refreshKey;
    if (!key) return;
    let cancelled = false, controller, inFlight = false;
    async function refresh() {
      if (cancelled || inFlight) return;
      inFlight = true; loading = true; controller = new AbortController();
      try {
        const [o, s, q] = await Promise.all([
          getJson("/api/overview", key, controller.signal),
          getJson("/api/usage/series?days=1", key, controller.signal),
          getJson("/api/providers/quota", key, controller.signal),
        ]);
        if (cancelled) return;
        overview = o; series = s; quotas = q; updatedAt = Date.now(); error = "";
      } catch (err) { if (!cancelled && err.name !== "AbortError") error = err.status ? "HTTP " + err.status : "Request unavailable"; }
      finally { inFlight = false; if (!cancelled) loading = false; }
    }
    refresh();
    const timer = setInterval(refresh, 60_000);
    return () => { cancelled = true; clearInterval(timer); controller?.abort(); };
  });
  const totals = $derived(series?.totals ?? null);
  const points = $derived(series?.points ?? []);
  const maxRequests = $derived(Math.max(1, ...points.map((p) => p.requests ?? 0)));
  const successRate = $derived(totals?.requests > 0 ? Math.round((totals.successes / totals.requests) * 100) : null);
  const quotaProviders = $derived(quotas?.providers ?? []);
  const gatewayStatus = $derived(overview?.status ?? "unknown");
  const stale = $derived(Boolean(error && updatedAt));
  const fmt = (v) => v == null ? "Unknown" : new Intl.NumberFormat().format(v);
  const time = (v) => v == null ? "Unknown" : new Date(v * 1000).toLocaleString(undefined, { timeZone:"UTC", hour:"2-digit", minute:"2-digit", hourCycle:"h23", timeZoneName:"short" });
  const updatedTime = $derived(updatedAt == null ? "Never" : new Date(updatedAt).toLocaleTimeString(undefined, { timeZone:"UTC", hour:"2-digit", minute:"2-digit", hourCycle:"h23", timeZoneName:"short" }));
  const quotaLabel = (p) => {
    if (p.stale) return "Stale reading";
    switch (p.state) {
      case "available": return "Available";
      case "exhausted": return "Exhausted";
      case "credits_required": return "Credits required";
      case "needs_key": return "Needs key";
      default: return "Unknown";
    }
  };
</script>
<svelte:head><title>Overview · Heterion Router</title></svelte:head>
<div class="overview-head"><div><h1>Overview</h1><p class="sub">Gateway activity and reported quota · rolling 24 hours, UTC</p></div><div class="toolbar"><span class="muted">Updated {updatedTime}</span><button class="primary" onclick={() => refreshKey++} disabled={loading} aria-label="Refresh overview">{loading ? "Refreshing…" : "Refresh"}</button></div></div>
{#if error}<div class={stale ? "error" : "notice"} role={stale ? "alert" : "status"}>{stale ? "Refresh failed; showing the previous snapshot (" + error + ")." : "Could not load overview: " + error}</div>{/if}
<section class="cards overview-summary" aria-label="Gateway summary">
<div class="card"><div class="value">{gatewayStatus}</div><div class="label">gateway status</div></div>
<div class="card"><div class="value">{overview ? overview.backends.length : "—"}</div><div class="label">live backends</div></div>
<div class="card"><div class="value">{totals ? fmt(totals.requests) : "—"}</div><div class="label">requests · 24h</div></div>
<div class="card"><div class="value">{successRate == null ? "Unknown" : successRate + "%"}</div><div class="label">successful · 24h</div></div>
</section>
<section class="overview-panel" aria-labelledby="activity-heading">
<div class="section-heading"><div><h2 id="activity-heading">Request activity</h2><p class="muted">Registered gateway requests by UTC hour</p></div><button class="nav" onclick={onUsage}>View usage</button></div>
{#if series && totals?.requests === 0}<p class="empty-state">No recorded requests in this 24-hour window.</p>
{:else if series}<div class="chart-wrap"><svg class="activity-chart" viewBox="0 0 720 190" role="img" aria-labelledby="chart-title chart-desc"><title id="chart-title">Requests per hour, last 24 hours UTC</title><desc id="chart-desc">Bars show successful requests in green and failed requests in red, with accessible values in the table below.</desc><line x1="0" y1="160" x2="720" y2="160" stroke="var(--border)" />
{#each points as point, i}{@const total = point.requests ?? 0}{@const barHeight = (total / maxRequests) * 130}{@const successHeight = total ? (point.successes / total) * barHeight : 0}{@const x = i * 30 + 4}<g><title>{time(point.start)}: {total} requests, {point.successes} successful, {point.failures} failed</title><rect x={x} y={160 - barHeight} width="20" height={barHeight} rx="2" fill="var(--bad)" /><rect x={x} y={160 - successHeight} width="20" height={successHeight} rx="2" fill="var(--ok)" /></g>{/each}
</svg><div class="chart-legend"><span><i class="legend-ok"></i>Successful</span><span><i class="legend-bad"></i>Failed</span><span class="muted">Times shown in UTC</span></div></div>
<details><summary>Accessible hourly data table</summary><table><caption>Registered requests by UTC hour during the selected 24-hour period</caption><thead><tr><th scope="col">Hour (UTC)</th><th class="num" scope="col">Requests</th><th class="num" scope="col">Successful</th><th class="num" scope="col">Failed</th></tr></thead><tbody>{#each points as point}<tr><th scope="row">{time(point.start)}</th><td class="num">{fmt(point.requests)}</td><td class="num">{fmt(point.successes)}</td><td class="num">{fmt(point.failures)}</td></tr>{/each}</tbody></table></details>
{:else}<p class="muted">Loading request history…</p>{/if}
</section>
<section class="overview-panel" aria-labelledby="gateway-heading"><h2 id="gateway-heading">Gateway</h2>{#if overview}<dl class="gateway-details"><div><dt>Backend</dt><dd>{overview.backend ?? "Unknown"}</dd></div><div><dt>Active connections</dt><dd>{fmt(overview.counts?.connections_active)} / {fmt(overview.counts?.connections_total)}</dd></div><div><dt>Combos</dt><dd>{fmt(overview.counts?.combos)}</dd></div><div><dt>API keys</dt><dd>{fmt(overview.counts?.api_keys)}</dd></div></dl><div class="toolbar">{#each overview.backends ?? [] as backend}<span class="tag ok">{backend}</span>{:else}<span class="muted">No live backends reported.</span>{/each}</div>{:else}<p class="muted">Gateway status unknown.</p>{/if}</section>
<section class="overview-panel" aria-labelledby="quota-heading"><div class="section-heading"><h2 id="quota-heading">Reported quota</h2><button class="nav" onclick={onModelsLimits}>Models &amp; Limits</button></div>
{#if quotaProviders.length}<div class="table-scroll"><table><caption>Latest reported provider quota readings; raw provider detail is not displayed.</caption><thead><tr><th scope="col">Provider</th><th scope="col">State</th><th class="num" scope="col">Remaining</th><th scope="col">Window</th><th scope="col">Reset</th><th scope="col">Measured (UTC)</th></tr></thead><tbody>{#each quotaProviders as provider}<tr><th scope="row" class="mono">{provider.provider ?? "Unknown"}</th><td><span class="tag" class:ok={provider.state === "available" && !provider.stale} class:warn={provider.stale || provider.state === "unknown"} class:bad={provider.state === "exhausted" || provider.state === "credits_required"}>{quotaLabel(provider)}</span></td><td class="num">{provider.remaining_percentage == null ? "Unknown" : provider.remaining_percentage + "%"}</td><td>{provider.window ?? "Unknown"}</td><td>{provider.resets_at ?? "Unknown"}</td><td>{provider.measured_at ?? "Unknown"}</td></tr>{/each}</tbody></table></div>
{:else if quotas}<p class="empty-state">No quota readings have been reported. Quota is unknown, not zero.</p>{:else}<p class="muted">Quota status unknown.</p>{/if}</section>
<style>
.overview-head,.section-heading{display:flex;justify-content:space-between;align-items:center;gap:16px}.overview-head{margin-bottom:16px}.overview-head .sub,.section-heading p{margin:0}.overview-summary{margin-bottom:18px}.overview-summary .value{text-transform:capitalize}.overview-panel{background:var(--panel);border:1px solid var(--border);border-radius:8px;padding:14px;margin:14px 0;min-width:0}.overview-panel h2{margin:0 0 6px}.overview-panel .section-heading{margin-bottom:12px}.overview-panel .nav{flex:none}.activity-chart{display:block;width:100%;height:auto;max-height:220px;overflow:visible}.chart-legend{display:flex;align-items:center;gap:16px;margin:8px 0 14px;font-size:12px}.chart-legend span{display:inline-flex;align-items:center;gap:6px}.chart-legend i{width:10px;height:10px;border-radius:2px}.legend-ok{background:var(--ok)}.legend-bad{background:var(--bad)}.empty-state{color:var(--muted);padding:22px 10px;text-align:center}details summary{cursor:pointer;padding:8px 0}.table-scroll{overflow-x:auto}.table-scroll table{min-width:680px}.gateway-details{display:grid;grid-template-columns:repeat(auto-fit,minmax(150px,1fr));gap:10px 18px;margin:10px 0 14px}.gateway-details div{min-width:0}.gateway-details dt{color:var(--muted);font-size:12px}.gateway-details dd{margin:2px 0 0;font-variant-numeric:tabular-nums}@media(max-width:640px){.overview-head,.section-heading{align-items:flex-start;flex-direction:column}.overview-head .toolbar{margin:0}}
</style>
