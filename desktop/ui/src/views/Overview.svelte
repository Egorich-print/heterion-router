<script>
  import { untrack } from "svelte";
  import { getJson } from "../api.js";
  import { percentage, timestamp, utc } from "./models-limits-data.mjs";
  let { key, onUsage = () => {}, onModelsLimits = () => {} } = $props();
  const paths = { overview: "/api/overview", series: "/api/usage/series?days=1", quotas: "/api/providers/quota", accounts: "/api/accounts/quota" };
  let snapshots = $state({ overview: {}, series: {}, quotas: {}, accounts: {} });
  let refresh;
  $effect(() => {
    if (!key) return;
    const auth = key;
    const controller = new AbortController();
    const pending = new Set();
    async function read(source) {
      if (pending.has(source) || controller.signal.aborted) return;
      pending.add(source);
      snapshots[source].loading = true;
      try {
        const data = await getJson(paths[source], auth, controller.signal);
        if (controller.signal.aborted) return;
        if (data?.connection_error || !data || (source === "accounts" && !Array.isArray(data.accounts))) {
          snapshots[source].error = "Снимок недоступен";
        } else snapshots[source] = {data, at: Date.now()};
      } catch (error) {
        if (!controller.signal.aborted) snapshots[source].error = Number.isInteger(error?.status) ? "HTTP " + error.status : "Снимок недоступен";
      } finally {
        pending.delete(source);
        if (!controller.signal.aborted) snapshots[source].loading = false;
      }
    }
    refresh = (source) => source ? read(source) : Object.keys(paths).forEach(read);
    untrack(() => refresh());
    const timer = setInterval(() => refresh(), 60_000);
    return () => { clearInterval(timer); controller.abort(); };
  });
  const overview = $derived(snapshots.overview.data);
  const series = $derived(snapshots.series.data);
  const quotas = $derived(snapshots.quotas.data);
  const loading = $derived(Object.values(snapshots).some((source) => source.loading));
  const gatewayStatus = $derived(snapshots.overview.error ? "Не удалось проверить шлюз" : overview?.status === "ok" ? "Шлюз доступен" : "Состояние шлюза неизвестно");
  const issue = $derived.by(() => {
    let next = null;
    for (const row of snapshots.accounts.data?.accounts ?? []) {
      if (row.is_active !== true || row.status !== "fresh") continue;
      const reading = row.reading;
      for (const [prefix, label] of [["short", row.provider === "codex" ? "5 ч" : "Короткое окно"], ["weekly", "Неделя"]]) {
        if (reading?.[prefix + "_remaining_pct"] !== 0) continue;
        const reset = reading[prefix + "_reset_at"];
        if (!next || (timestamp(reset) ?? Infinity) < (timestamp(next.reset) ?? Infinity)) next = {provider: row.provider, label, reset, checked: reading.checked_at};
      }
    }
    return next;
  });
  const totals = $derived(series?.totals ?? null);
  const points = $derived(series?.points ?? []);
  const maxRequests = $derived(Math.max(1, ...points.map((p) => p.requests ?? 0)));
  const successRate = $derived(totals?.requests > 0 ? Math.round((totals.successes / totals.requests) * 100) : null);
  const quotaProviders = $derived((quotas?.providers ?? []).filter((row) => !row.connection_id));
  const fmt = (v) => v == null ? "Нет данных" : new Intl.NumberFormat("ru-RU").format(v);
  const time = (v) => v == null || v === 0 ? "Нет данных" : utc(v);
  const sourceNames = { overview: "Шлюз", series: "История запросов", quotas: "Квоты площадок", accounts: "Квоты аккаунтов" };
  const quotaLabel = (p) => {
    if (p.stale) return "Устаревший замер";
    switch (p.state) {
      case "available": return "Доступно";
      case "exhausted": return "Исчерпано";
      case "credits_required": return "Нужен баланс";
      case "needs_key": return "Нужен ключ";
      default: return "Нет данных";
    }
  };
</script>
<svelte:head><title>Обзор · Heterion Router</title></svelte:head>
<div class="overview-head"><div><h1>Обзор</h1><p class="sub">Состояние и активность шлюза</p></div><button class="primary" aria-disabled={loading} onclick={() => refresh?.()}>{loading ? "Получаем снимки…" : "Обновить"}</button></div>
<section class="overview-panel status-panel" aria-label="Состояние шлюза и ближайшая проблема">
  <h2>{gatewayStatus}</h2>
  <p class="muted">Последняя успешная проверка: {time(snapshots.overview.at)}</p>
  {#if issue}
    <p class="limit">Исчерпана квота аккаунта {issue.provider} · {issue.label}</p>
    <p class="muted">Измерено {time(issue.checked)} · Сброс {time(issue.reset)}</p>
  {:else if snapshots.accounts.data}
    <p class="muted">В свежих замерах нет исчерпанных окон аккаунтов</p>
  {:else}
    <p class="muted">Нет снимка квот аккаунтов</p>
  {/if}
  {#each Object.entries(snapshots) as [source, snapshot] (source)}
    {#if snapshot.error}<div class="toolbar"><span role="status">{sourceNames[source]}: {snapshot.error} · Снимок {time(snapshot.at)}</span><button aria-disabled={Boolean(snapshot.loading)} onclick={() => refresh?.(source)}>Повторить</button></div>{/if}
  {/each}
</section>
<section class="overview-panel" aria-labelledby="activity-heading">
<div class="section-heading"><div><h2 id="activity-heading">Активность запросов</h2><p class="muted">Последние 24 часа · UTC</p></div><button class="nav" onclick={onUsage}>Использование · 24 ч</button></div>
{#if totals}<p>Всего: {fmt(totals.requests)} · Доля успешных: {successRate == null ? "Нет данных" : successRate + " %"} · Снимок {time(series.as_of)}</p>{/if}
{#if series && totals?.requests === 0}<p class="empty-state">За последние 24 часа запросов не было.</p>
{:else if series}<div class="chart-wrap"><svg class="activity-chart" viewBox="0 0 720 190" role="img" aria-labelledby="chart-title chart-desc"><title id="chart-title">Запросы по часам, последние 24 часа UTC</title><desc id="chart-desc">Значения успешных и неуспешных запросов приведены в таблице под графиком.</desc><line x1="0" y1="160" x2="720" y2="160" stroke="var(--border)" />
{#each points as point, i}{@const total = point.requests ?? 0}{@const barHeight = (total / maxRequests) * 130}{@const successHeight = total ? (point.successes / total) * barHeight : 0}{@const x = i * 30 + 4}<g><title>{time(point.start)}: {total} запросов, {point.successes} успешных, {point.failures} сбоев</title><rect x={x} y={160 - barHeight} width="20" height={barHeight} rx="2" fill="var(--bad)" /><rect x={x} y={160 - successHeight} width="20" height={successHeight} rx="2" fill="var(--paper)" /></g>{/each}
</svg><div class="chart-legend"><span><i class="legend-ok"></i>Успешные</span><span><i class="legend-bad"></i>Сбои</span><span class="muted">Время в UTC</span></div></div>
<details><summary>Почасовые значения</summary><table><caption>Запросы по часам за последние 24 часа, UTC</caption><thead><tr><th scope="col">Час (UTC)</th><th class="num" scope="col">Запросы</th><th class="num" scope="col">Успешные</th><th class="num" scope="col">Сбои</th></tr></thead><tbody>{#each points as point}<tr><th scope="row">{time(point.start)}</th><td class="num">{fmt(point.requests)}</td><td class="num">{fmt(point.successes)}</td><td class="num">{fmt(point.failures)}</td></tr>{/each}</tbody></table></details>
{:else}<p class="muted">{snapshots.series.loading ? "Получаем историю запросов…" : "Нет истории запросов"}</p>{/if}
</section>
<section class="overview-panel" aria-labelledby="gateway-heading"><h2 id="gateway-heading">Шлюз</h2>{#if overview}<dl class="gateway-details"><div><dt>Бэкенд</dt><dd>{overview.backend ?? "Нет данных"}</dd></div><div><dt>Активные подключения</dt><dd>{fmt(overview.counts?.connections_active)} / {fmt(overview.counts?.connections_total)}</dd></div><div><dt>Комбинации</dt><dd>{fmt(overview.counts?.combos)}</dd></div><div><dt>Ключи API</dt><dd>{fmt(overview.counts?.api_keys)}</dd></div></dl><div class="toolbar">{#each overview.backends ?? [] as backend}<span class="tag ok">{backend}</span>{:else}<span class="muted">Нет работающих бэкендов.</span>{/each}</div>{:else}<p class="muted">Состояние шлюза неизвестно.</p>{/if}</section>
<section class="overview-panel" aria-labelledby="quota-heading"><div class="section-heading"><h2 id="quota-heading">Замеры площадок</h2><button class="nav" onclick={onModelsLimits}>Модели и лимиты</button></div>
{#if quotaProviders.length}<div class="table-scroll"><table><caption>Последние замеры площадок без привязки к аккаунту</caption><thead><tr><th scope="col">Провайдер</th><th scope="col">Состояние</th><th class="num" scope="col">Остаток</th><th scope="col">Окно</th><th scope="col">Сброс UTC</th><th scope="col">Измерено UTC</th></tr></thead><tbody>{#each quotaProviders as provider}<tr><th scope="row" class="mono">{provider.provider ?? "Нет данных"}</th><td><span class="tag" class:ok={provider.state === "available" && !provider.stale} class:warn={provider.stale || provider.state === "unknown"} class:bad={provider.state === "exhausted" || provider.state === "credits_required"}>{quotaLabel(provider)}</span></td><td class="num">{percentage(provider.remaining_percentage)}</td><td>{provider.window ?? "Нет данных"}</td><td>{time(provider.resets_at)}</td><td>{time(provider.measured_at)}</td></tr>{/each}</tbody></table></div>
{:else if quotas}<p class="empty-state">Нет общих замеров. Это не означает нулевой остаток.</p>{:else}<p class="muted">Состояние квоты неизвестно.</p>{/if}</section>
<style>
.overview-head,.section-heading{display:flex;justify-content:space-between;align-items:center;gap:16px;flex-wrap:wrap}.overview-head{margin-bottom:16px}.overview-head .sub,.section-heading p{margin:0}.status-panel .limit{color:var(--limit)}.overview-panel{background:var(--panel);border:1px solid var(--border);border-radius:3px;padding:14px;margin:14px 0;min-width:0}.overview-panel h2{margin:0 0 6px}.overview-panel .section-heading{margin-bottom:12px}.overview-panel .nav{flex:none}.activity-chart{display:block;width:100%;height:auto;max-height:220px;overflow:visible}.chart-legend{display:flex;align-items:center;gap:16px;margin:8px 0 14px;font-size:12px}.chart-legend span{display:inline-flex;align-items:center;gap:6px}.chart-legend i{width:10px;height:10px;border-radius:2px}.legend-ok{background:var(--paper)}.legend-bad{background:var(--bad)}.empty-state{color:var(--muted);padding:22px 10px;text-align:center}details summary{cursor:pointer;padding:8px 0}.table-scroll{overflow-x:auto}.table-scroll table{min-width:680px}.gateway-details{display:grid;grid-template-columns:repeat(auto-fit,minmax(150px,1fr));gap:10px 18px;margin:10px 0 14px}.gateway-details div{min-width:0}.gateway-details dt{color:var(--muted);font-size:12px}.gateway-details dd{margin:2px 0 0;font-variant-numeric:tabular-nums}@media(max-width:640px){.overview-head,.section-heading{align-items:flex-start;flex-direction:column}}
</style>
