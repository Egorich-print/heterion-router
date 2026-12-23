<script>
  import { untrack } from "svelte";
  import { getJson } from "../api.js";

  const WINDOWS = [1, 7, 30, 90];
  const WINDOW_LABELS = { 1: "24 часа", 7: "7 дней", 30: "30 дней", 90: "90 дней" };
  const FIELDS = ["input_tokens", "output_tokens", "cache_read_tokens"];
  const FIELD_NAMES = ["Вход, ток.", "Выход, ток.", "Кэш, ток."];
  const METRIC_LABELS = { requests: "Запросы", tokens: "Токены", errors: "Ошибки" };
  const METRIC_TITLES = { requests: "Запросы по времени", tokens: "Токены по времени", errors: "Записанные ошибки" };
  const METRIC_UNITS = { requests: "запросы", tokens: "токены", errors: "ошибки" };
  const SERIES_COLORS = ["var(--paper)", "var(--muted)", "var(--limit)"];
  const DONUT_COLORS = ["#4f8cff", "#3fb950", "#d29922", "#f85149", "#a371f7", "#8b98a9"];
  const numbers = new Intl.NumberFormat("ru-RU");
  const dateTimeFormat = new Intl.DateTimeFormat("ru-RU", {
    timeZone: "UTC", month: "short", day: "numeric", hour: "2-digit", minute: "2-digit", hour12: false,
  });
  const timeFormat = new Intl.DateTimeFormat("ru-RU", {
    timeZone: "UTC", hour: "2-digit", minute: "2-digit", hour12: false,
  });

  let { key, initialDays = 7 } = $props();
  let days = $state(untrack(() => initialDays)), metric = $state("requests"), provider = $state(""), model = $state("");
  let snapshot = $state(null), snapshotFilter = $state(""), filterOptions = $state(null), loading = $state(false), error = $state(""), requestId = 0;

  function filterKey() {
    const p = new URLSearchParams({ days: String(days) });
    if (provider) p.set("provider", provider);
    if (model) p.set("model", model);
    return p.toString();
  }

  $effect(() => {
    if (!key) return;
    const query = filterKey(), controller = new AbortController(), id = ++requestId;
    loading = true; error = "";
    getJson("/api/usage/series?" + query, key, controller.signal)
      .then((value) => {
        if (id === requestId) {
          snapshot = value; snapshotFilter = query;
          if (!provider && !model) filterOptions = value;
        }
      })
      .catch((err) => { if (id === requestId && err.name !== "AbortError") error = err.message; })
      .finally(() => { if (id === requestId) loading = false; });
    return () => controller.abort();
  });

  const current = $derived(snapshot && snapshotFilter === filterKey() ? snapshot : null);
  const rows = $derived(current?.points ?? []);
  const totals = $derived(current?.totals);
  const bucket = $derived(current?.bucket ?? 0);
  const chartFields = $derived(metric === "tokens" ? FIELDS : [metric === "errors" ? "failures" : "requests"]);
  const chartMaximum = $derived(Math.max(1, ...rows.flatMap((p) => chartFields.map((f) => p[f] ?? 0))));
  const topProviders = $derived(current ? (current.by_provider.length > 5 ? [...current.by_provider.slice(0, 5), { other: true, requests: current.by_provider.slice(5).reduce((sum, row) => sum + row.requests, 0) }] : current.by_provider) : []);
  const providerTotal = $derived(topProviders.reduce((sum, row) => sum + row.requests, 0));
  const donutCircumference = 276.46;
  const providers = $derived((filterOptions?.by_provider ?? []).filter((row) => !row.other && row.provider));
  const models = $derived((filterOptions?.by_model ?? []).filter((row) => !row.other && row.model && (!provider || row.provider === provider)));
  const summary = $derived(current ? summaryItems(current, metric) : []);
  const hasGap = $derived(rows.some((point) => chartFields.some((field) => point[field] == null)));

  function compact(n) {
    if (n == null) return "—";
    if (n >= 1e6) return (n / 1e6).toFixed(1).replace(".", ",") + " млн";
    if (n >= 1e3) return (n / 1e3).toFixed(1).replace(".", ",") + " тыс.";
    return numbers.format(n);
  }
  function exact(n) { return n == null ? "—" : numbers.format(n); }
  function dateLabel(s, date = false) {
    return (date ? dateTimeFormat : timeFormat).format(new Date(s * 1000)) + " UTC";
  }
  function bucketLabel(seconds) {
    if (seconds === 3600) return "1 ч";
    if (seconds === 86400) return "1 день";
    return seconds + " с";
  }
  function coverage(field) {
    const c = totals?.coverage?.[field];
    return c
      ? "Заявлено " + c.reported + " · оценка " + c.estimated + " · история " + c.historical + " · неизвестно " + c.unknown
      : "Покрытие недоступно";
  }
  function latencyText(t) {
    const p50 = t?.latency?.p50_ms == null ? "Нет данных" : compact(t.latency.p50_ms) + " мс";
    const p95 = t?.latency?.p95_ms == null ? "Нет данных" : compact(t.latency.p95_ms) + " мс";
    return "p50 " + p50 + " · p95 " + p95 + " · " + (t?.latency?.samples ?? 0) + " замеров";
  }
  function summaryItems(value, selectedMetric) {
    const t = value.totals;
    if (selectedMetric === "tokens") {
      return [
        ["Запросы", compact(t.requests)],
        ["Успешно", compact(t.successes)],
        ["Сбои", compact(t.failures)],
        ["Кэш, ток.", compact(t.cache_read_tokens)],
        ["Задержка", latencyText(t)],
      ];
    }
    if (selectedMetric === "errors") {
      return [
        ["Запросы", compact(t.requests)],
        ["Успешно", compact(t.successes)],
        ["Вход, ток.", compact(t.input_tokens)],
        ["Выход, ток.", compact(t.output_tokens)],
        ["Кэш, ток.", compact(t.cache_read_tokens)],
      ];
    }
    return [
      ["Успешно", compact(t.successes)],
      ["Сбои", compact(t.failures)],
      ["Вход, ток.", compact(t.input_tokens)],
      ["Выход, ток.", compact(t.output_tokens)],
      ["Кэш, ток.", compact(t.cache_read_tokens)],
    ];
  }

  function seriesColor(field, index) {
    if (metric === "errors") return "var(--failure)";
    if (metric === "tokens") return SERIES_COLORS[index % SERIES_COLORS.length];
    return "var(--paper)";
  }
  function xCenter(index, count) {
    const unit = 668 / Math.max(1, count);
    return 46 + index * unit + Math.max(2, unit - 2) / 2;
  }
  function barX(index, count) {
    const unit = 668 / Math.max(1, count);
    return 46 + index * unit;
  }
  function barWidth(count) {
    return Math.max(2, 668 / Math.max(1, count) - 2);
  }
  function barHeight(value, max) {
    return value == null ? 0 : Math.max(1, value / Math.max(1, max) * 168);
  }
  function barY(value, max) {
    return 194 - barHeight(value, max);
  }
  function yFor(value, max) {
    return 194 - (value ?? 0) / Math.max(1, max) * 168;
  }
  function tokenPath(field) {
    let path = "";
    let penDown = false;
    rows.forEach((point, index) => {
      const value = point[field];
      if (value == null) { penDown = false; return; }
      const x = xCenter(index, rows.length);
      const y = yFor(value, chartMaximum);
      path += (penDown ? " L " : " M ") + x.toFixed(2) + " " + y.toFixed(2);
      penDown = true;
    });
    return path;
  }

  function providerClick(row) {
    provider = row.other ? "" : (provider === row.provider ? "" : row.provider ?? "");
    model = "";
  }
  function modelClick(row) {
    if (row.other) { model = ""; provider = ""; }
    else if (model === row.model && provider === row.provider) { model = ""; provider = ""; }
    else { provider = row.provider ?? ""; model = row.model ?? ""; }
  }
</script>
<svelte:head><title>Использование · Heterion Router</title></svelte:head>
<h1>Использование</h1><p class="sub">Запросы, токены и ошибки, записанные шлюзом за одно окно UTC.</p>
<div class="toolbar" aria-label="Фильтры использования">
  <label>Период <select bind:value={days} aria-label="Окно истории">{#each WINDOWS as d}<option value={d}>{WINDOW_LABELS[d]}</option>{/each}</select></label>
  <label>Провайдер <select bind:value={provider} onchange={() => model = ""} aria-label="Фильтр по провайдеру"><option value="">Все провайдеры</option>{#each providers as row}<option value={row.provider}>{row.provider}</option>{/each}</select></label>
  <label>Модель <select bind:value={model} aria-label="Фильтр по модели"><option value="">Все модели</option>{#each models as row}<option value={row.model}>{row.provider}/{row.model}</option>{/each}</select></label>
  <div class="metric-tabs" role="group" aria-label="Метрика графика">{#each ["requests", "tokens", "errors"] as choice}<button aria-pressed={metric === choice} onclick={() => metric = choice}>{METRIC_LABELS[choice]}</button>{/each}</div>
  {#if loading}<span class="muted" role="status">Обновляем…</span>{/if}
</div>
{#if error}<div class="error" role="alert">Не удалось загрузить выбранные фильтры: {error}{#if snapshot} Предыдущий снимок оставлен только для {snapshotFilter.replaceAll("&", ", ")}.{/if}</div>{/if}
{#if snapshot && !current && !loading && !error}<p class="muted">Предыдущий снимок скрыт: он относится к другим фильтрам.</p>{/if}
{#if current}
  <section class="summary" aria-label="Сводка за период">
    <div class="summary-items">
      {#each summary as [label, value] (label)}
        <span class="summary-item"><span class="summary-label">{label}</span> <strong>{value}</strong></span>
      {/each}
    </div>
    {#if metric !== "tokens"}<p class="summary-meta muted">Задержка: {latencyText(current.totals)}</p>{/if}
    <details class="coverage"><summary>Покрытие токенов</summary>
      {#each FIELDS as field, i}<p class="muted">{FIELD_NAMES[i]}: {coverage(field)}</p>{/each}
    </details>
    {#if totals.requests === 0}<p class="muted note">Запросов в этом окне не записано: нули — измеренные значения, пропуски — отсутствие измерения.</p>{/if}
  </section>
  <section class="panel chart-panel" aria-labelledby="history-title">
    <div class="section-heading chart-heading">
      <div class="chart-title-block"><h2 id="history-title">{METRIC_TITLES[metric]}</h2><p class="period">{dateLabel(current.from, true)} — {dateLabel(current.to, true)} · шаг {bucketLabel(bucket)}</p></div>
      <div class="legend">{#each chartFields as field, i}<span><i style:--series={seriesColor(field, i)}></i>{metric === "tokens" ? FIELD_NAMES[i] : metric === "errors" ? "Ошибки" : "Запросы"}</span>{/each}</div>
    </div>
    <svg class="history-chart" viewBox="0 0 720 220" role="img" aria-labelledby="history-title history-desc" preserveAspectRatio="none"><desc id="history-desc">{METRIC_LABELS[metric]} по интервалам UTC. Измеренный ноль касается оси, отсутствие измерения даёт разрыв.</desc>
      {#each [0, 1, 2, 3] as line}<line x1="46" x2="714" y1={18 + line * 52} y2={18 + line * 52} class="gridline" />{/each}
      <line x1="46" x2="714" y1="194" y2="194" class="axis-line" />
      {#if metric === "tokens"}
        {#each chartFields as field, si}
          {#if tokenPath(field)}<path d={tokenPath(field)} fill="none" stroke={seriesColor(field, si)} stroke-width="2" vector-effect="non-scaling-stroke" />{/if}
          {#each rows as point, i}
            {#if point[field] != null}<circle cx={xCenter(i, rows.length)} cy={yFor(point[field], chartMaximum)} r="3" fill={seriesColor(field, si)}><title>{dateLabel(point.start)} · {FIELD_NAMES[si]}: {exact(point[field])}</title></circle>{/if}
          {/each}
        {/each}
      {:else}
        {#each rows as point, i}
          {#if point[chartFields[0]] != null}<rect x={barX(i, rows.length)} y={barY(point[chartFields[0]], chartMaximum)} width={barWidth(rows.length)} height={barHeight(point[chartFields[0]], chartMaximum)} rx="2" fill={seriesColor(chartFields[0], 0)}><title>{dateLabel(point.start)}: {exact(point[chartFields[0]])}</title></rect>{/if}
        {/each}
      {/if}
      <text x="42" y="215">{rows.length ? dateLabel(rows[0].start, true) : ""}</text><text x="714" y="215" text-anchor="end">{rows.length ? dateLabel(rows[rows.length - 1].start, true) : ""}</text>
    </svg>
    <p class="muted chart-note">Ноль — измеренное значение и касается оси. Разрыв — отсутствие измерения, не ноль.{#if metric === "tokens" || hasGap} Пропуски токенов приходят как null и не дорисовываются как ноль.{/if}</p>
    <h3>Точные значения по интервалам · UTC</h3><div class="table-wrap"><table><caption class="sr-only">Точные итоги по интервалам UTC</caption><thead><tr><th>Интервал (UTC)</th><th class="num">Запросы</th><th class="num">Ошибки</th><th class="num">Вход, ток.</th><th class="num">Выход, ток.</th><th class="num">Кэш, ток.</th></tr></thead><tbody>{#each rows as p}<tr><td class="mono">{dateLabel(p.start, true)}</td><td class="num">{exact(p.requests)}</td><td class="num">{exact(p.failures)}</td><td class="num">{exact(p.input_tokens)}</td><td class="num">{exact(p.output_tokens)}</td><td class="num">{exact(p.cache_read_tokens)}</td></tr>{/each}</tbody></table></div>
  </section>
  <section class="panel breakdown"><div class="section-heading"><div><h2>Запросы по провайдерам</h2><p>Топ-5 сервера + «Другое» · выберите строку, чтобы отфильтровать</p></div></div><div class="donut-wrap">
    <svg class="donut" viewBox="0 0 120 120" role="img" aria-label="Запросы по провайдерам: {topProviders.map((r) => (r.other ? "Другое" : r.provider) + ": " + compact(r.requests)).join(", ")}">
      {#each topProviders as row, i}{#if providerTotal > 0}{@const length = donutCircumference * row.requests / providerTotal}{@const offset = -donutCircumference * topProviders.slice(0, i).reduce((sum, prev) => sum + prev.requests, 0) / providerTotal}<circle cx="60" cy="60" r="44" fill="none" stroke={row.other ? DONUT_COLORS[5] : DONUT_COLORS[i]} stroke-width="12" stroke-dasharray={length + " " + (donutCircumference - length)} stroke-dashoffset={offset} transform="rotate(-90 60 60)" />{/if}{/each}
      <text x="60" y="57" text-anchor="middle">{compact(totals.requests)}</text><text x="60" y="72" text-anchor="middle" class="donut-caption">запросы</text></svg>
    <div class="donut-legend">{#each topProviders as row, i}<button class="legend-row" aria-pressed={row.other ? !provider : provider === row.provider} onclick={() => providerClick(row)}><i style:--series={row.other ? DONUT_COLORS[5] : DONUT_COLORS[i]}></i><span>{row.other ? "Другое" : row.provider ?? "Неизвестный провайдер"}</span><b>{compact(row.requests)}</b></button>{/each}</div>
  </div></section>
  <h2>Провайдеры</h2><div class="table-wrap"><table><caption class="sr-only">Итоги по провайдерам</caption><thead><tr><th>Провайдер</th><th class="num">Запросы</th><th class="num">Ошибки</th><th class="num">Вход, ток.</th><th class="num">Выход, ток.</th><th class="num">Кэш, ток.</th></tr></thead><tbody>{#each current.by_provider as row}<tr><td><button class="table-filter" aria-pressed={provider === row.provider && !row.other} onclick={() => providerClick(row)}>{row.other ? "Другое" : row.provider ?? "Неизвестно"}</button></td><td class="num">{exact(row.requests)}</td><td class="num">{exact(row.failures)}</td><td class="num">{exact(row.input_tokens)}</td><td class="num">{exact(row.output_tokens)}</td><td class="num">{exact(row.cache_read_tokens)}</td></tr>{/each}</tbody></table></div>
  <h2>Модели</h2><div class="table-wrap"><table><caption class="sr-only">Итоги по моделям и провайдерам</caption><thead><tr><th>Провайдер</th><th>Модель</th><th class="num">Запросы</th><th class="num">Ошибки</th><th class="num">Вход, ток.</th><th class="num">Выход, ток.</th><th class="num">Кэш, ток.</th></tr></thead><tbody>{#each current.by_model as row}<tr><td class="mono">{row.provider ?? "Неизвестно"}</td><td><button class="table-filter mono" aria-pressed={provider === row.provider && model === row.model} onclick={() => modelClick(row)}>{row.other ? "Другое" : row.model ?? "Неизвестно"}</button></td><td class="num">{exact(row.requests)}</td><td class="num">{exact(row.failures)}</td><td class="num">{exact(row.input_tokens)}</td><td class="num">{exact(row.output_tokens)}</td><td class="num">{exact(row.cache_read_tokens)}</td></tr>{/each}</tbody></table></div>
{:else if loading}<p class="muted">Загружаем историю использования…</p>{:else if !error}<p class="muted">Выберите фильтры, чтобы загрузить записанное использование.</p>{/if}
<style>
  :global(.content){max-width:1440px}
  .toolbar label{display:flex;align-items:center;gap:7px;color:var(--muted);font-size:.75rem;line-height:1rem}
  .metric-tabs{display:inline-flex;gap:2px;align-items:center}
  .metric-tabs button{border:0;border-block-end:2px solid transparent;border-radius:0;background:transparent;color:var(--muted);min-height:var(--dense-row-height);padding:.25rem .5rem;font:inherit;cursor:pointer}
  .metric-tabs button[aria-pressed="true"]{color:var(--paper);border-block-end-color:var(--paper)}
  .metric-tabs button:hover{color:var(--paper)}
  .panel,.summary{border:1px solid var(--border);border-radius:var(--radius);background:var(--panel)}
  .summary{padding:8px 12px;margin-bottom:14px;display:flex;flex-wrap:wrap;gap:6px 16px;align-items:baseline}
  .summary-items{display:flex;flex-wrap:wrap;gap:4px 16px;align-items:baseline}
  .summary-item{display:inline-flex;align-items:baseline;gap:6px;white-space:nowrap}
  .summary-label{color:var(--muted);font-size:.75rem;line-height:1rem}
  .summary-item strong{font-variant-numeric:tabular-nums;font-size:.875rem}
  .summary-meta,.summary .note{margin:0;font-size:.75rem;line-height:1rem;flex-basis:100%}
  .coverage{font-size:.75rem;line-height:1rem;color:var(--muted)}
  .coverage summary{cursor:pointer}
  .coverage p{margin:.25rem 0}
  .chart-panel,.breakdown{padding:14px 16px;margin-bottom:14px}
  .section-heading{display:flex;justify-content:space-between;gap:12px;align-items:flex-start;flex-wrap:wrap}
  .chart-title-block{display:flex;flex-wrap:wrap;align-items:baseline;gap:4px 12px}
  .section-heading h2,.breakdown h2{margin:0;color:var(--text);font-size:1rem}
  .period{margin:0;color:var(--muted);font-size:.75rem;line-height:1rem;font-variant-numeric:tabular-nums}
  .section-heading p{margin:0;color:var(--muted);font-size:.75rem;line-height:1rem}
  .legend{display:flex;gap:12px;flex-wrap:wrap;color:var(--muted);font-size:.75rem}
  .legend span,.legend-row{display:flex;align-items:center;gap:6px}
  .legend i,.legend-row i{width:9px;height:9px;border-radius:50%;background:var(--series);display:inline-block;flex:none}
  .history-chart{display:block;width:100%;height:260px;overflow:visible;margin-top:10px}
  .history-chart text{fill:var(--muted);font-size:10px}
  .gridline{stroke:var(--border);stroke-width:1}
  .axis-line{stroke:var(--control);stroke-width:1}
  .chart-note{font-size:.75rem;line-height:1rem;margin:4px 0 10px}
  .chart-panel h3{font-size:.875rem;margin:12px 0 6px}
  .breakdown h2{font-size:1rem;margin-bottom:3px}
  .donut-wrap{display:flex;align-items:center;gap:18px;padding-top:12px}
  .donut{width:135px;height:135px;flex:none}
  .donut text{fill:var(--text);font-size:13px;font-weight:650}
  .donut text.donut-caption{fill:var(--muted);font-size:8px;font-weight:400}
  .donut-legend{flex:1;min-width:0}
  .legend-row{width:100%;padding:6px 5px;border:0;border-radius:var(--radius);background:transparent;color:var(--text);text-align:left;font:inherit;cursor:pointer}
  .legend-row span{flex:1;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}
  .legend-row b{font-variant-numeric:tabular-nums}
  .legend-row[aria-pressed="true"]{background:var(--selected);box-shadow:inset 2px 0 var(--paper)}
  .table-wrap{overflow-x:auto;border:1px solid var(--border);border-radius:var(--radius)}
  .table-wrap table{min-width:680px;border:0;border-radius:0}
  .table-wrap th,.table-wrap td{white-space:nowrap}
  .table-filter{padding:2px 4px;border:0;background:transparent;color:var(--paper);cursor:pointer;font:inherit;text-align:left;text-decoration:underline;text-underline-offset:.2em}
  .table-filter:hover{color:var(--text)}
  .sr-only{position:absolute;width:1px;height:1px;padding:0;margin:-1px;overflow:hidden;clip:rect(0,0,0,0);white-space:nowrap;border:0}
  @media(max-width:620px){.section-heading{flex-direction:column}.donut-wrap{flex-direction:column;align-items:stretch}}
</style>
