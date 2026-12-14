<script>
  import { tick } from "svelte";
  import { getJson } from "../api.js";

  let { key } = $props();
  let limit = $state(50);
  let rows = $state(null);
  let appLines = $state([]);
  let appLoading = $state(false);
  let error = $state("");
  let tab = $state("calls");
  let opened = $state(null);
  let detailEl = $state(null);
  let lastRow = null;

  $effect(() => {
    if (!key) return;
    const count = limit;
    let cancelled = false;
    getJson(`/api/logs?limit=${count}`, key)
      .then((payload) => {
        if (cancelled) return;
        rows = payload.logs;
        const nextError = cleanDiagnostic(payload.error);
        error = nextError;
        if (opened !== null && (!rows || opened >= rows.length)) opened = null;
      })
      .catch((err) => {
        if (!cancelled) error = Number.isInteger(err?.status) ? "HTTP " + err.status : cleanDiagnostic(err?.message) || "Не удалось прочитать ответ шлюза";
      });
    return () => { cancelled = true; };
  });

  async function loadAppLogs() {
    if (!key) return;
    appLoading = true;
    try {
      const payload = await getJson(`/api/logs/app?limit=${limit}`, key);
      appLines = payload.lines ?? [];
    } catch (_err) {
      appLines = [];
    }
    appLoading = false;
  }

  const shortTime = (value) => (value ?? "").replace("T", " ").replace(/\.\d+Z?$/, "");

  function cleanDiagnostic(value) {
    let text = String(value ?? "")
      .replace(/\x1b\[[0-?]*[ -/]*[@-~]/g, "")
      .replace(/\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)/g, "")
      .replace(/[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]+/g, " ")
      .replace(/\s+/g, " ")
      .trim();
    let hideNext = false;
    return text.split(" ").filter(Boolean).map((word) => {
      if (hideNext) { hideNext = false; return "[скрыто]"; }
      if (/^bearer$/i.test(word)) { hideNext = true; return word; }
      if (/^(sk-|oc_sk_|sk-ant-|ghp_|xoxb-|eyJ)/.test(word)) return "[скрыто]";
      if (/^(api[_-]?key|key|token|secret|password|authorization)=/i.test(word)) {
        return word.split("=")[0] + "=[скрыто]";
      }
      return word;
    }).join(" ");
  }

  function statusInfo(status) {
    const raw = status === null || status === undefined ? "" : String(status).trim();
    const code = /^\d+$/.test(raw) ? Number(raw) : NaN;
    if (!Number.isFinite(code)) return { label: "Нет кода", cls: "neutral" };
    if (code === 429) return { label: "Ограничение", cls: "limit" };
    if (code >= 500) return { label: "Сбой", cls: "bad" };
    if (code >= 400) return { label: "Ошибка запроса", cls: "neutral" };
    if (code >= 200 && code < 300) return { label: "Успех", cls: "signal" };
    if (code >= 300 && code < 400) return { label: "Перенаправление", cls: "neutral" };
    return { label: "Нет кода", cls: "neutral" };
  }

  function tokenText(value) {
    return value === null || value === undefined ? "—" : String(value);
  }

  function rowReason(row) {
    const info = statusInfo(row.status);
    const summary = cleanDiagnostic(row.error_summary);
    if (summary) return info.cls === "signal" ? summary : info.label + " · " + summary;
    return info.cls === "signal" ? "—" : info.label;
  }

  function openRow(index, event) {
    if (opened === index) {
      closeRow();
      return;
    }
    opened = index;
    lastRow = event.currentTarget;
    tick().then(() => detailEl?.focus());
  }

  function closeRow() {
    if (opened === null) return;
    opened = null;
    const target = lastRow;
    tick().then(() => { if (target?.isConnected) target.focus(); });
  }

  function detailKeydown(event) {
    if (event.key === "Escape") {
      event.preventDefault();
      event.stopPropagation();
      closeRow();
    }
  }
</script>

<svelte:head><title>Журнал · Heterion Router</title></svelte:head>
<h1>Журнал</h1>
<p class="sub">Последние вызовы API и журнал приложения.</p>

<div class="toolbar">
  <div class="tabs" role="group" aria-label="Источник журнала">
    <button class="choice" aria-pressed={tab === 'calls'} onclick={() => { tab = 'calls'; }}>Вызовы API</button>
    <button class="choice" aria-pressed={tab === 'app'} onclick={() => { tab = 'app'; loadAppLogs(); }}>Приложение</button>
  </div>
  {#if tab === 'calls'}
    <label>
      Строк
      <select bind:value={limit} aria-label="Число строк">
        <option value={25}>25</option>
        <option value={50}>50</option>
        <option value={100}>100</option>
        <option value={250}>250</option>
      </select>
    </label>
  {/if}
</div>

{#if tab === 'calls'}
  {#if error}<div class="error" role="alert">{error}</div>{/if}
  {#if rows}
    <div class="log-table" role="region" aria-label="Последние вызовы API">
      <div class="log-head" aria-hidden="true">
        <span>Время (UTC)</span><span>HTTP</span><span>Модель</span><span class="num">Задержка, мс</span><span>Причина</span>
      </div>
      {#each rows as row, i (i + ':' + (row.timestamp ?? '') + ':' + (row.model ?? '') + ':' + (row.status ?? ''))}
        {@const info = statusInfo(row.status)}
        <button class="log-row" aria-expanded={opened === i} onclick={(event) => openRow(i, event)}>
          <span class="mono muted col-time">{shortTime(row.timestamp)}</span>
          <span class="col-status"><span class="tag {info.cls}">{row.status ?? "—"}</span></span>
          <span class="mono col-model clip">{row.model ?? row.requested_model ?? "—"}</span>
          <span class="num col-duration">{row.duration_ms ?? "—"}</span>
          <span class="col-reason clip">{rowReason(row)}</span>
        </button>
        {#if opened === i}
          <!-- svelte-ignore a11y_no_noninteractive_element_interactions (Escape returns focus to the row.) -->
          <section class="log-detail" aria-label="Диагностика вызова" tabindex="-1" bind:this={detailEl} onkeydown={detailKeydown}>
            <div class="toolbar detail-head"><h2>Диагностика вызова</h2><button type="button" onclick={closeRow}>Свернуть</button></div>
            <dl class="detail-grid">
              <div><dt>Время (UTC)</dt><dd class="mono">{shortTime(row.timestamp) || "Нет данных"}</dd></div>
              <div><dt>HTTP-код</dt><dd><span class="tag {info.cls}">{row.status ?? "—"}</span> <span class="muted">{info.label}</span></dd></div>
              <div><dt>Провайдер</dt><dd class="mono">{row.provider ?? "Нет данных"}</dd></div>
              <div><dt>Модель</dt><dd class="mono">{row.model ?? row.requested_model ?? "Нет данных"}{#if row.requested_model && row.model && row.requested_model !== row.model}<br /><span class="muted">Запрошена: <bdi>{row.requested_model}</bdi></span>{/if}</dd></div>
              {#if row.combo_name}<div><dt>Комбо</dt><dd class="mono">{row.combo_name}</dd></div>{/if}
              <div><dt>Задержка</dt><dd>{row.duration_ms === null || row.duration_ms === undefined ? "Нет данных" : row.duration_ms + " мс"}</dd></div>
              <div><dt>Расход</dt><dd>Вход: {tokenText(row.tokens_input)} · Выход: {tokenText(row.tokens_output)}</dd></div>
              <div><dt>Идентификатор запроса</dt><dd class="muted">Нет в ответе API /api/logs</dd></div>
              <div class="span"><dt>Причина</dt><dd class="reason-text">{cleanDiagnostic(row.error_summary) || (info.cls === "signal" ? "Запрос завершён успешно" : info.label)}</dd></div>
            </dl>
          </section>
        {/if}
      {/each}
    </div>
    {#if rows.length === 0}
      <p class="muted">Вызовы API ещё не записаны.</p>
    {/if}
  {:else if !error}
    <p class="muted">Загрузка…</p>
  {/if}
{:else}
  {#if appLoading}<p class="muted">Загрузка…</p>
  {:else if appLines.length === 0}
    <p class="muted">Записей журнала приложения пока нет.</p>
  {:else}
    <div class="app-logs">
      {#each appLines as line}
        <div class="log-line mono">{line}</div>
      {/each}
    </div>
  {/if}
{/if}

<p class="sub">Журнал приложения пишется в <code>gateway.log</code> в каталоге данных (уровень RUST_LOG).</p>
<style>
  .tabs{display:flex;gap:4px}
  .choice{border:1px solid transparent;background:transparent;color:var(--muted);min-height:var(--row-height);padding:.25rem .5rem;border-radius:var(--radius);cursor:pointer;font:inherit}
  .choice:hover{color:var(--paper)}
  .choice[aria-pressed="true"]{color:var(--paper);border-block-end:2px solid var(--paper)}
  .log-table{container-type:inline-size;border-top:1px solid var(--rule)}
  .log-head,.log-row,.log-detail{display:grid;gap:.75rem;align-items:center;min-width:0;padding:.4375rem .5rem}
  .log-head,.log-row{grid-template-columns:minmax(9rem,1fr) 4.5rem minmax(8rem,1.2fr) 6rem minmax(12rem,2fr)}
  .log-head{color:var(--muted);font-size:.75rem;line-height:1rem;font-weight:600;border-bottom:1px solid var(--rule);background:var(--bg)}
  .log-row{width:100%;border:0;border-bottom:1px solid var(--rule);background:transparent;color:var(--text);text-align:left;font:inherit;cursor:pointer;min-height:var(--row-height)}
  .log-row:hover{background:var(--raised)}
  .log-row[aria-expanded="true"]{background:var(--selected);box-shadow:inset 2px 0 var(--paper)}
  .clip{display:block;min-width:0;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}
  .num{text-align:right;font-variant-numeric:tabular-nums}
  .tag.signal{color:var(--signal)}
  .tag.limit{color:var(--limit)}
  .tag.neutral{color:var(--muted)}
  .tag.bad{color:var(--failure)}
  .log-detail{display:block;background:var(--raised);padding:.75rem;margin-block:0;border-bottom:1px solid var(--rule);overflow-wrap:anywhere}
  .log-detail:focus{outline:2px solid var(--paper);outline-offset:2px}
  .detail-head{margin:0 0 .5rem}
  .detail-head h2{margin:0;font-size:1rem}
  .detail-grid{display:grid;grid-template-columns:repeat(auto-fit,minmax(12rem,1fr));gap:.5rem 1rem;margin:0}
  .detail-grid div{min-width:0}
  .detail-grid .span{grid-column:1 / -1}
  .detail-grid dt{color:var(--muted);font-size:.75rem;line-height:1rem}
  .detail-grid dd{margin:.125rem 0 0;min-width:0}
  .reason-text{white-space:normal;overflow-wrap:anywhere}
  .app-logs{max-height:32rem;overflow:auto;border:1px solid var(--rule);border-radius:var(--radius);background:var(--panel);padding:4px}
  .log-line{padding:2px 6px;overflow-wrap:anywhere;color:var(--text)}
  @container (max-width:45rem){
    .log-head{display:none}
    .log-row{grid-template-columns:minmax(0,1fr) auto minmax(0,1.5fr)}
    .col-model,.col-duration{display:none}
  }
</style>
