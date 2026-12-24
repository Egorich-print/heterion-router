<script>
  import { tick, untrack } from "svelte";
  import { getJson } from "../api.js";
  import {
    FRESHNESS_LABELS, PAGE_SIZE, REASONS as reasons, REFRESH_MS, SUPPORTS as supports,
    modelRows, nearestReset, number, percentage, reanchor, snapshotReader, utc,
  } from "./models-limits-data.mjs";

  let { key, onOpenConnection = () => {} } = $props();
  const sources = {
    catalog: "Каталог моделей",
    matrix: "Матрица поддержки",
    accounts: "Лимиты аккаунтов",
    quotas: "Замеры провайдеров",
    connections: "Подключения",
  };
  const feeds = {
    models: ["catalog", "matrix"],
    accounts: ["accounts", "connections"],
    linked: ["quotas", "connections"],
    shared: ["quotas"],
  };
  const empty = () => Object.fromEntries(Object.keys(sources).map((id) => [id, { rows: null }]));
  let snapshots = $state.raw(empty());
  let reader;

  let section = $state("models"), limitScope = $state("accounts");
  let provider = $state(""), support = $state(""), staleOnly = $state(false);
  const searches = $state({ models: "", limits: "" });
  const search = $derived(searches[section]);
  const scopeIds = $derived(section === "models" ? ["models"] : ["accounts", "linked", "shared"]);
  const active = $derived(section === "models" ? "models" : limitScope);
  const positions = $state(Object.fromEntries(Object.keys(feeds).map((id) => [id, { start: 0, selected: null }])));
  const anchors = {};
  let tableWrap = $state(), refreshButton = $state(), range = $state(), searchBox = $state();
  let viewVersion = 0;

  const states = {
    available: "Доступно", exhausted: "Исчерпано", credits_required: "Требуются средства",
    needs_key: "Нужен ключ", unknown: "Нет замера", fresh: "Свежий замер",
    stale: "Устарело", disabled: "Отключено", unsupported: "Не поддерживается",
  };
  const windows = { rate_limit: "Ограничение частоты", daily: "Сутки", weekly: "Неделя", credits: "Кредиты", unknown: "Нет данных" };

  // Keep the large payloads and indexes unchanged on loading/error updates.
  const catalog = $derived(snapshots.catalog.rows);
  const matrix = $derived(snapshots.matrix.rows);
  const accounts = $derived(snapshots.accounts.rows);
  const quotas = $derived(snapshots.quotas.rows);
  const connections = $derived(snapshots.connections.rows);
  const matrixById = $derived(new Map((matrix ?? []).map((p) => [p.id, p.reason])));
  const connectionsById = $derived(new Map((connections ?? []).map((c) => [c.id, c])));
  const measuredIds = $derived(new Set((quotas ?? []).map((q) => q.connection_id).filter(Boolean)));
  const catalogProviders = $derived(new Set((catalog ?? []).filter((p) => p.models?.length).map((p) => p.provider)));
  const providerOptions = $derived([...new Set([
    ...matrixById.keys(), ...(catalog ?? []).map((p) => p.provider),
    ...(quotas ?? []).map((q) => q.provider), ...(accounts ?? []).map((a) => a.provider),
    ...(connections ?? []).map((c) => c.provider), ...(provider ? [provider] : []),
  ])].sort());

  const models = $derived(modelRows(catalog, matrix));
  function quotaRow(row, kind) {
    const id = row.connection_id;
    const connection = connectionsById.get(id);
    return {
      ...row, kind, id, name: connection?.name || id || row.provider,
      key: JSON.stringify([kind, row.provider, id ?? null, row.window ?? null]),
      query: [row.provider, id, connection?.name, row.window].filter(Boolean).join(" ").toLowerCase(),
    };
  }
  const accountRows = $derived((accounts ?? []).map((a) => quotaRow(a, "account")));
  const quotaRows = $derived((quotas ?? []).map((q) => quotaRow(q, "quota")));
  const linkedRows = $derived(quotaRows.filter((q) => q.id).concat(
    quotas === null ? [] : (connections ?? [])
      .filter((c) => c.is_active && !measuredIds.has(c.id))
      .map((c) => quotaRow({ provider: c.provider, connection_id: c.id }, "unmeasured")),
  ));
  const sharedRows = $derived(quotaRows.filter((q) => !q.id));
  const modelQuery = $derived(searches.models.trim().toLowerCase());
  const limitQuery = $derived(searches.limits.trim().toLowerCase());
  const matches = (row, query) => (!provider || provider === row.provider) && (!query || row.query.includes(query));
  const visibleModels = $derived(models.filter((r) => matches(r, modelQuery) && (!support || support === r.code)));
  const visibleAccounts = $derived(accountRows.filter((r) => matches(r, limitQuery) && (!staleOnly || r.status === "stale")));
  const visibleLinked = $derived(linkedRows.filter((r) => matches(r, limitQuery) && (!staleOnly || r.stale === true)));
  const visibleShared = $derived(sharedRows.filter((r) => matches(r, limitQuery) && (!staleOnly || r.stale === true)));
  const filtered = $derived({ models: visibleModels, accounts: visibleAccounts, linked: visibleLinked, shared: visibleShared });
  const current = $derived(filtered[active]);
  const position = $derived(positions[active]);
  const start = $derived(position.start);
  const end = $derived(Math.min(start + PAGE_SIZE, current.length));
  const page = $derived(current.slice(start, end));
  const dataSource = $derived(feeds[active][0]);
  const connectionsCount = $derived(new Set(filtered.accounts.map((a) => a.id).filter(Boolean)).size);
  const reading = $derived(feeds[active].some((id) => snapshots[id].loading));

  function refreshAll() {
    for (const id of Object.keys(sources)) reader?.read(id);
  }
  $effect(() => {
    const sessionKey = key;
    snapshots = empty();
    if (!sessionKey) return;
    reader = snapshotReader(getJson, sessionKey, publish);
    untrack(refreshAll);
    const timer = setInterval(refreshAll, REFRESH_MS);
    return () => {
      clearInterval(timer);
      reader.close();
      reader = null;
    };
  });

  const tableScrolls = () => tableWrap && getComputedStyle(tableWrap).overflowY === "auto";
  const headerBottom = () => Math.max(0, tableWrap?.querySelector("thead th")?.getBoundingClientRect().bottom ?? 0);
  function scrollTable(delta) {
    if (!tableWrap || !delta) return;
    if (tableScrolls()) tableWrap.scrollTop += delta;
    else window.scrollBy(0, delta);
  }
  function capture() {
    if (!tableWrap) return anchors[active];
    const edge = headerBottom();
    for (const part of tableWrap.querySelectorAll("[data-row-key]")) {
      if (part.getBoundingClientRect().bottom > edge) {
        const row = part.hasAttribute("data-row") ? part : part.previousElementSibling;
        return { key: row.dataset.row, offset: row.getBoundingClientRect().top - edge };
      }
    }
    return anchors[active];
  }

  function restore(anchor, focusKey, focusNode) {
    const id = active;
    const version = ++viewVersion;
    tick().then(() => {
      if (version !== viewVersion || id !== active) return;
      const row = (key) => key == null ? null : tableWrap?.querySelector("[data-row=" + CSS.escape(key) + "]");
      const target = row(anchor?.key);
      if (target) {
        scrollTable(target.getBoundingClientRect().top - headerBottom() - anchor.offset);
      } else if (tableScrolls()) {
        tableWrap.scrollTop = 0;
      } else if (tableWrap) {
        // In the stacked layout the page owns vertical scrolling. Only move
        // back to the table when its start is already above the viewport.
        scrollTable(Math.min(0, tableWrap.getBoundingClientRect().top));
      }
      if (focusNode && (document.activeElement === document.body || (document.activeElement === focusNode && focusNode.disabled))) {
        const fallback = row(focusKey)?.querySelector("button") ?? range ?? refreshButton;
        (focusNode.isConnected && !focusNode.disabled ? focusNode : fallback)?.focus({ preventScroll: true });
      }
    });
  }

  function publish(source, patch) {
    const id = active;
    const before = "rows" in patch ? filtered : null;
    const focused = document.activeElement;
    const focusInTable = tableWrap?.contains(focused);
    const focusInPage = focusInTable || range?.parentElement?.contains(focused);
    const focusKey = focusInTable ? focused.closest("[data-row-key]")?.dataset.rowKey : null;
    if (before) anchors[id] = capture();
    snapshots = { ...snapshots, [source]: { ...snapshots[source], ...patch } };
    if (!before) return;
    if (focused?.dataset.retrySource === source) {
      tick().then(() => {
        if (!focused.isConnected && document.activeElement === document.body) refreshButton?.focus({ preventScroll: true });
      });
    }
    for (const name of Object.keys(feeds)) {
      const old = before[name], next = filtered[name];
      if (old === next || !old.length) continue;
      const pos = positions[name];
      let anchor = anchors[name];
      const indexes = new Map(next.map((row, i) => [row.key, i]));
      let result = reanchor(old, next, pos.start, anchor?.key, indexes);
      let nextFocus;
      if (name === id && focusKey) {
        const focus = reanchor(old, next, pos.start, focusKey, indexes);
        nextFocus = focus.key;
        const i = indexes.get(nextFocus);
        if (i < result.start || i >= result.start + PAGE_SIZE) {
          result = focus;
          anchor = null;
        }
      }
      if (!indexes.has(pos.selected)) pos.selected = null;
      pos.start = result.start;
      anchors[name] = { key: result.key, offset: anchor?.offset ?? 0 };
      if (name === id) restore(anchors[name], nextFocus, focusInPage ? focused : null);
    }
  }

  function switchView(nextSection, nextScope = limitScope) {
    if (nextSection === section && nextScope === limitScope) return;
    anchors[active] = capture();
    section = nextSection;
    limitScope = nextScope;
    restore(anchors[active]);
  }
  function reset(ids) {
    for (const id of ids) {
      positions[id].start = 0;
      delete anchors[id];
    }
    restore();
  }
  function pageTo(next) {
    position.start = next;
    delete anchors[active];
    restore();
    const focused = document.activeElement;
    tick().then(() => {
      if (focused?.disabled && (document.activeElement === focused || document.activeElement === document.body)) {
        range?.focus({ preventScroll: true });
      }
    });
  }
  function clearFilters() {
    const resetIds = provider ? Object.keys(feeds) : scopeIds;
    searches[section] = provider = "";
    if (section === "models") support = "";
    else staleOnly = false;
    reset(resetIds);
    searchBox?.focus({ preventScroll: true });
  }

  const amount = (row) => Number.isFinite(row.context_length) ? number(row.context_length) : "Нет данных";
  const shortWindow = (row) => row.provider === "codex" ? "5 ч" : "Короткое окно";
  const windowName = (row) => windows[row.window] ?? row.window ?? "Нет данных";
  const stateName = (row) => row.kind === "account" ? states[row.status] ?? "Неизвестно" :
    (states[row.exhausted ? "exhausted" : (row.state ?? "unknown")] ?? "Неизвестно") + (row.stale ? " · Устарело" : "");
  function compactId(id) {
    if (id.length <= 42) return id;
    const chars = [...id];
    return chars.length <= 42 ? id : chars.slice(0, 25).join("") + "…" + chars.slice(-13).join("");
  }
  function toggle(event, row) {
    position.selected = position.selected === row.key ? null : row.key;
    if (position.selected) event.currentTarget.focus({ preventScroll: true });
  }
  function closeDetails(event) {
    if (event.key !== "Escape") return;
    event.preventDefault();
    event.stopPropagation();
    closeDetailsButton(event);
  }
  function closeDetailsButton(event) {
    const button = event.currentTarget.closest("tr")?.previousElementSibling?.querySelector("button");
    position.selected = null;
    button?.focus({ preventScroll: true });
  }
</script>

{#snippet sourceStatus(id)}
  {@const snapshot = snapshots[id]}
  <div class="source-status">
    <span role="status">
      <strong>{sources[id]}:</strong>
      {#if snapshot.loading} получаем снимок…{/if}
      {#if snapshot.error} недоступно · {snapshot.error}.{/if}
      {#if snapshot.updated}
        {snapshot.error ? "Показываем снимок от" : "Получен"} {utc(snapshot.updated)}
      {:else if !snapshot.loading && !snapshot.error} снимка нет.{/if}
    </span>
    {#if snapshot.error}
      <button type="button" data-retry-source={id} aria-disabled={!!snapshot.loading} onclick={() => reader?.read(id)}>Повторить<span class="sr-only">: {sources[id]}</span></button>
    {/if}
  </div>
{/snippet}

{#snippet fullId(label, id)}
  <label class="full-id">{label}
    <textarea class="mono" rows="2" readonly value={id} onfocus={(e) => e.currentTarget.select()} onkeydown={closeDetails}></textarea>
  </label>
{/snippet}

<svelte:head><title>Модели и лимиты · Heterion Router</title></svelte:head>
<div class="screen" lang="ru">
  <div class="heading toolbar">
    <div><h1>Модели и лимиты</h1><p class="sub">Снимки шлюза · без запросов к провайдерам</p></div>
    <button class="refresh" type="button" bind:this={refreshButton} aria-disabled={reading} onclick={() => { if (!reading) refreshAll(); }}>{reading ? "Получаем снимок…" : "Обновить снимки"}</button>
  </div>
  <div class="toolbar sections" role="group" aria-label="Раздел">
    <button type="button" aria-pressed={section === "models"} onclick={() => switchView("models")}>Модели{#if catalog} · {number(filtered.models.length)}{/if}</button>
    <button type="button" aria-pressed={section === "limits"} onclick={() => switchView("limits")}>Лимиты{#if accounts} · {number(connectionsCount)} подключений{/if}</button>
  </div>
  <div class="toolbar filters">
    <label>Провайдер
      <select value={provider} onchange={(e) => { provider = e.currentTarget.value; reset(Object.keys(feeds)); }}>
        <option value="">Все провайдеры</option>
        {#each providerOptions as p (p)}<option value={p}>{p}</option>{/each}
      </select>
    </label>
    <label>Поиск
      <input type="search" size="14" bind:this={searchBox} value={search} placeholder={section === "models" ? "ID модели" : "Имя или ID"} oninput={(e) => { searches[section] = e.currentTarget.value; reset(scopeIds); }} />
    </label>
    {#if section === "models"}
      <label>Поддержка
        <select value={support} onchange={(e) => { support = e.currentTarget.value; reset(["models"]); }}>
          <option value="">Любая</option>
          {#each Object.entries(supports) as [id, label] (id)}<option value={id}>{label}</option>{/each}
        </select>
      </label>
    {:else}
      <label><input type="checkbox" checked={staleOnly} onchange={(e) => { staleOnly = e.currentTarget.checked; reset(scopeIds); }} /> Только устаревшие</label>
    {/if}
  </div>

  {#if section === "limits"}
    <div class="toolbar sections" role="group" aria-label="Область замеров">
      <button type="button" aria-pressed={active === "accounts"} onclick={() => switchView("limits", "accounts")}>Аккаунты</button>
      <button type="button" aria-pressed={active === "linked"} onclick={() => switchView("limits", "linked")}>Замеры подключений</button>
      <button type="button" aria-pressed={active === "shared"} onclick={() => switchView("limits", "shared")}>Общие замеры</button>
    </div>
  {/if}

  <div class="source-line">
    {#each feeds[active] as id (id)}
      {#if id === dataSource || snapshots[id].error}{@render sourceStatus(id)}{/if}
    {/each}
  </div>
  <p class="guide muted">
    {#if active === "models"}Запись в каталоге не гарантирует выполнение запроса.
    {:else if active === "accounts"}Два окна на аккаунт. Общая квота не подставляется.
    {:else if active === "linked"}«Нет замера»: для подключения нет записи в снимке.
    {:else}Без привязки к аккаунту. Остатки разных окон не складываются.{/if}
  </p>

  {#if snapshots[dataSource].rows && !current.length}
    <p role="status">
      {#if active === "models" && provider && !catalogProviders.has(provider)}
        Для <bdi>{provider}</bdi> нет сохранённого каталога. {reasons[matrixById.get(provider)] ?? "Причина неизвестна"}. См. раздел «Провайдеры».
      {:else if search || provider || (active === "models" ? support : staleOnly)}
        Нет совпадений.
      {:else}
        В снимке нет записей для этой области.
      {/if}
    </p>
    {#if search || provider || (active === "models" ? support : staleOnly)}
      <button type="button" onclick={clearFilters}>Сбросить фильтры</button>
    {/if}
  {:else if current.length}
    {@const countUnit = active === "models" ? "моделей" : active === "accounts" ? "подключений" : active === "linked" ? "строк" : "замеров"}
    <nav class="toolbar pager" aria-label="Страницы таблицы">
      <button type="button" disabled={start === 0} onclick={() => pageTo(0)}>В начало</button>
      <button type="button" disabled={start === 0} onclick={() => pageTo(Math.max(0, start - PAGE_SIZE))}>Назад</button>
      <span class="range" role="status" tabindex="-1" bind:this={range}>{number(start + 1)}–{number(end)} из {number(current.length)} {countUnit}</span>
      <button type="button" disabled={end >= current.length} onclick={() => pageTo(end)}>Вперёд</button>
      <button type="button" disabled={end >= current.length} onclick={() => pageTo(Math.floor((current.length - 1) / PAGE_SIZE) * PAGE_SIZE)}>В конец</button>
    </nav>
    {#key active}
      <div class="table-wrap" bind:this={tableWrap}>
        <table>
          <caption class="sr-only">{active === "models" ? "Каталог моделей" : active === "accounts" ? "Лимиты аккаунтов" : active === "linked" ? "Замеры по подключениям" : "Общие замеры провайдеров"}</caption>
          <thead><tr>
            <th scope="col">Провайдер</th>
            {#if active === "models"}
              <th scope="col">Модель (ID)</th><th class="secondary num" scope="col">Контекст, токены</th>
              <th scope="col">Поддержка</th><th class="secondary" scope="col">Каталог, UTC</th>
            {:else if active === "accounts"}
              <th scope="col">Аккаунт</th><th scope="col">Состояние</th>
              <th class="window-pct num" scope="col">5 ч / короткое</th><th class="window-pct num" scope="col">Неделя</th>
              <th class="secondary" scope="col">Ближайший сброс, UTC</th><th class="secondary" scope="col">Измерено, UTC</th>
            {:else}
              <th scope="col">{active === "linked" ? "Подключение" : "Окно"}</th><th scope="col">Состояние</th>
              <th class="secondary num" scope="col">Остаток</th><th class="secondary" scope="col">Сброс, UTC</th><th class="secondary" scope="col">Измерено, UTC</th>
            {/if}
          </tr></thead>
          <tbody>
            {#each page as row (row.key)}
              {@const expanded = position.selected === row.key}
              {@const label = active === "models" ? row.id : active === "shared" ? windowName(row) : row.name}
              <tr data-row={row.key} data-row-key={row.key} class:expanded>
                <td class="mono"><bdi>{row.provider}</bdi></td>
                <th scope="row">
                  <button type="button" class="row-toggle" aria-expanded={expanded} aria-label={"Подробности: " + label} onclick={(e) => toggle(e, row)} onkeydown={(e) => { if (expanded && e.key === "Escape") position.selected = null; }}>
                    <bdi class="mono">{compactId(label)}</bdi>
                  </button>
                </th>
                {#if active === "models"}
                  <td class="secondary num">{amount(row)}</td><td>{#if row.stale}Устарело · {/if}{supports[row.code]}</td><td class="secondary">{utc(row.catalogAt)}</td>
                {:else if active === "accounts"}
                  <td>{stateName(row)}</td><td class="window-pct num">{percentage(row.reading?.short_remaining_pct)}</td><td class="window-pct num">{percentage(row.reading?.weekly_remaining_pct)}</td>
                  <td class="secondary">{nearestReset(row.reading, shortWindow(row))}</td><td class="secondary">{utc(row.reading?.checked_at)}</td>
                {:else}
                  <td>{stateName(row)}{#if active === "linked"}<div class="muted">{windowName(row)}</div>{/if}</td>
                  <td class="secondary num">{percentage(row.remaining_percentage)}</td><td class="secondary">{utc(row.resets_at)}</td><td class="secondary">{utc(row.measured_at)}</td>
                {/if}
              </tr>
              {#if expanded}
                <!-- svelte-ignore a11y_no_noninteractive_element_interactions (Escape closes details from any focused child.) -->
                <tr data-row-key={row.key} class="detail" onkeydown={closeDetails}>
                  <td colspan={active === "models" ? 5 : active === "accounts" ? 7 : 6}>
                    {#if active === "models"}
                      {@render fullId("Полный ID модели (можно скопировать)", row.id)}
                      {#if row.connection_id}{@render fullId("ID подключения", row.connection_id)}{/if}
                      <div>Поддержка: {supports[row.code]} — {row.reasonText}</div>
                      <div>Свежесть: {FRESHNESS_LABELS[row.freshness]} · Контекст: {amount(row)} · Каталог: {utc(row.catalogAt)}</div>
                      <div>Источник: {row.source || "сохранённый каталог провайдера"}</div>
                    {:else if active === "accounts"}
                      {@render fullId("ID подключения (можно скопировать)", row.id)}
                      <div>{shortWindow(row)}: {percentage(row.reading?.short_remaining_pct)} · Сброс: {utc(row.reading?.short_reset_at)}</div>
                      <div>Неделя: {percentage(row.reading?.weekly_remaining_pct)} · Сброс: {utc(row.reading?.weekly_reset_at)}</div>
                      <div>Измерено: {utc(row.reading?.checked_at)} · Источник: <code>GET /api/accounts/quota</code></div>
                    {:else}
                      {#if row.id}{@render fullId("ID подключения (можно скопировать)", row.id)}{/if}
                      <div>Окно: {windowName(row)} · Остаток: {percentage(row.remaining_percentage)}</div>
                      <div>Сброс: {utc(row.resets_at)} · Измерено: {utc(row.measured_at)}</div>
                      <div>Источник: <code>GET /api/providers/quota</code></div>
                    {/if}
                    {#if active === "models" && row.connection_id}
                      <button type="button" onkeydown={closeDetails} onclick={() => onOpenConnection({ provider: row.provider, connectionId: row.connection_id })}>Открыть подключение</button>
                    {:else if active !== "models" && row.id}
                      <button type="button" onkeydown={closeDetails} onclick={() => onOpenConnection({ provider: row.provider, connectionId: row.id })}>Открыть подключение</button>
                    {/if}
                    <button type="button" onclick={closeDetailsButton} onkeydown={closeDetails}>Свернуть подробности</button>
                  </td>
                </tr>
              {/if}
            {/each}
          </tbody>
        </table>
      </div>
    {/key}
  {/if}
</div>

<style>
  .screen { container-type: inline-size; display: flex; flex-direction: column; gap: .375rem; min-width: 0; }
  .screen .toolbar { min-height: 0; margin: 0; gap: .25rem .5rem; }
  .heading { justify-content: space-between; align-items: center; }
  h1 { margin: 0; }
  .heading .sub { margin: 0; }
  .screen button { font: inherit; color: var(--paper); background: var(--raised); border: 1px solid var(--control); border-radius: var(--radius); padding: .125rem .375rem; cursor: pointer; }
  .screen button:disabled, .screen button[aria-disabled="true"] { color: var(--muted); cursor: default; }
  .screen button.refresh { background: var(--paper); color: var(--bg); padding: .25rem .625rem; }
  .screen button.refresh[aria-disabled="true"] { background: var(--raised); color: var(--pending); }
  .sections button { border-color: transparent; background: transparent; }
  .sections button[aria-pressed="true"] { border-bottom-color: var(--paper); }
  .screen :is(button,input,select,textarea,.range):focus-visible { outline: 2px solid var(--paper); outline-offset: 2px; box-shadow: 0 0 0 2px var(--bg); }
  .filters label { display: flex; flex-wrap: wrap; align-items: center; gap: .25rem; min-width: 0; }
  .filters input[type="search"], .filters select { min-height: 1.75rem; padding: .125rem .375rem; }
  .source-line { display: flex; flex-wrap: wrap; gap: .25rem .75rem; }
  .source-status, .guide { color: var(--muted); margin: 0; font-size: .75rem; line-height: 1rem; }
  .source-status button { margin-inline-start: .25rem; }
  .pager { font-size: .75rem; line-height: 1rem; }
  .table-wrap { min-height: 0; min-width: 0; overflow-anchor: none; scroll-padding-block-start: 2.5rem; }
  table { border-collapse: separate; border-spacing: 0; border-radius: 0; background: var(--bg); overflow: visible; }
  th, td { padding: .1875rem .375rem; overflow-wrap: anywhere; }
  th { font-size: inherit; letter-spacing: normal; text-transform: none; }
  thead th { position: sticky; top: 0; background: var(--raised); color: var(--muted); z-index: 1; font-size: .75rem; line-height: 1rem; }
  th.num, td.num { text-align: right; font-variant-numeric: tabular-nums; }
  .expanded, .detail { background: var(--raised); }
  .expanded td:first-child { box-shadow: inset 2px 0 var(--paper); }
  .screen .row-toggle { background: transparent; padding: .125rem .25rem; border-color: transparent; text-align: start; }
  .screen .row-toggle:hover, .screen .row-toggle[aria-expanded="true"] { text-decoration: underline; }
  .row-toggle bdi { font-size: inherit; }
  .detail td { padding: .5rem .75rem; }
  .detail button { margin-top: .25rem; }
  .full-id { display: block; margin-bottom: .25rem; }
  .full-id textarea { display: block; min-height: 0; width: min(100%, 56rem); }
  .sr-only { position: absolute; width: 1px; height: 1px; overflow: hidden; clip-path: inset(50%); white-space: nowrap; }
  @media (min-width: 48.01em) and (min-height: 30em) {
    .screen { block-size: calc(100dvh - 2 * var(--content-padding)); }
    .table-wrap { flex: 1 1 0; min-block-size: 7rem; overflow: auto; }
  }
  @container (max-width: 48rem) { .secondary { display: none; } }
  @container (max-width: 27rem) { .window-pct { display: none; } }
</style>
