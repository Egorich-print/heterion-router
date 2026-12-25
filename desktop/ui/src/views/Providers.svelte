<script>
  import { apiBase, getJson, patchJson, postJson } from "../api.js";

  import { tick, untrack } from "svelte";
  import { snapshotReader, percentage, timestamp, utc } from "./models-limits-data.mjs";
  let { key, connectionTarget = null } = $props();
  let tab = $state("connections"), query = $state(""), opened = $state(null);
  let snapshots = $state({ connections: {}, matrix: {}, accounts: {} });
  let reader;
  let detail = $state(null), list = $state(null), connectionInput = $state(null);
  let usedTarget = $state(null);
  let error = $state(""), notice = $state(""), onlyProblems = $state(false);
  let savingId = $state(null), restartPending = $state(false), restarting = $state(false);
  const safeError = (err) => Number.isInteger(err?.status) ? "HTTP " + err.status : "Не удалось прочитать ответ шлюза";
  const stamp = ({loading, updated, error}) => [loading ? "Получаем снимок…" : error, updated ? "Получено " + utc(updated) : "Нет снимка"].filter(Boolean).join(" · ");
  const connections = $derived(snapshots.connections.rows ?? null);
  const matrix = $derived(snapshots.matrix.rows ?? null);
  const quotaFor = (row) => (snapshots.accounts.rows ?? []).find((q) => q.connection_id && q.connection_id === row.id && q.provider === row.provider);
  const authExpired = (row) => {
    const expiry = timestamp(row.expires_at);
    return ["expired", "needs_relogin"].includes(row.test_status) || (row.auth_type === "oauth" && expiry !== null && expiry <= Date.now());
  };
  const needsAttention = (row) => !row.is_active || !row.has_credential || !row.servable || Boolean(row.last_error) || authExpired(row);
  const stateOf = (row) => !row.is_active ? "Отключено" : authExpired(row) ? "Авторизация истекла" : needsAttention(row) ? "Нужно внимание" : "Включено";
  const quotaState = (account) => ({ fresh: "Свежий замер", stale: "Устарело", disabled: "Отключено", unsupported: "Не поддерживается", needs_key: "Нужен ключ" })[account?.status] ?? "Нет замера";
  const fmtTime = (value) => value === 0 ? "Нет данных" : utc(value);
  const shortName = (provider) => provider === "codex" ? "5 ч" : "Короткое окно";
  const rowIndex = (id) => shown.findIndex((row) => row.id === id);
  async function select(id) {
    const closing = opened === id;
    opened = closing ? null : id;
    await tick();
    if (closing) (list?.children[rowIndex(id)] ?? connectionInput)?.focus();
    else detail?.focus();
  }
  async function publish(source, patch) {
    const active = source === tab && list && patch.rows ? list : null;
    const hadDetailsFocus = active && source === "connections" && detail?.contains(document.activeElement);
    const before = active ? (source === "connections" ? shown : matrixShown).map((row) => row.id) : [];
    const box = active?.getBoundingClientRect();
    const first = active ? [...active.children].findIndex((child) => child.getBoundingClientRect().bottom > box.top) : -1;
    const offset = first < 0 ? 0 : active.children[first].getBoundingClientRect().top - box.top;
    snapshots[source] = { ...snapshots[source], ...patch };
    if (first < 0 && !hadDetailsFocus) return;
    await tick();
    if (active !== list || source !== tab) return;
    if (hadDetailsFocus && !selected) connectionInput?.focus({ preventScroll: true });
    if (first < 0) return;
    const next = new Map((source === "connections" ? shown : matrixShown).map((row, i) => [row.id, i]));
    for (let distance = 0; distance < before.length; distance++) {
      const index = next.get(before[first + distance]) ?? next.get(before[first - distance]);
      if (index === undefined) continue;
      list.scrollTop += list.children[index].getBoundingClientRect().top - list.getBoundingClientRect().top - offset;
      break;
    }
  }
  $effect(() => {
    if (!key) return;
    const active = snapshotReader(getJson, key, publish);
    reader = active;
    untrack(() => { for (const source of ["connections", "matrix", "accounts"]) active.read(source); });
    return () => active.close();
  });
  let positions = { connections: 0, matrix: 0 };
  async function switchTab(next) {
    if (tab === next) return;
    positions[tab] = list?.scrollTop ?? 0;
    tab = next;
    await tick();
    if (list) list.scrollTop = positions[next];
  }
  $effect(() => {
    if (!connectionTarget || connectionTarget === usedTarget || !connections) return;
    const { provider, connectionId } = connectionTarget;
    if (!provider || !connectionId || !connections.some((row) => row.provider === provider && row.id === connectionId)) return;
    usedTarget = connectionTarget;
    tick().then(async () => {
      await switchTab("connections");
      if (rowIndex(connectionId) < 0) { query = ""; onlyProblems = false; }
      if (opened !== connectionId) await select(connectionId);
      list?.children[rowIndex(connectionId)]?.scrollIntoView({ block: "nearest" });
      detail?.focus();
    });
  });
  const load = () => reader?.read("connections");
  const loadMatrix = () => { if (probingId === null) return reader?.read("matrix"); };
  const loadQuota = () => reader?.read("accounts");

  async function save(row, patch) {
    if (savingId !== null) return;
    savingId = row.id;
    error = "";
    notice = "";
    try {
      const updated = await patchJson(`/api/connections/${row.id}`, key, patch);
      if (updated.restart_required) {
        restartPending = true;
        notice =
          "Активность сохранена. Чтобы применить изменение, перезапустите шлюз.";
      } else {
        notice = "Сохранено.";
      }
      await Promise.all([load(), loadQuota()]);
    } catch (err) {
      error = safeError(err);
    } finally {
      savingId = null;
    }
  }

  async function restartNow() {
    if (restarting) return;
    restarting = true;
    error = "";
    try {
      const probe = async () => {
        const res = await fetch(`${apiBase()}/healthz`, { cache: "no-store", signal: AbortSignal.timeout(3000) });
        if (!res.ok) throw new Error("Не удалось проверить состояние шлюза.");
        return res.json();
      };
      const before = await probe();
      if (!(before.started_unix > 0)) throw new Error("Не удалось определить время запуска шлюза.");
      let available = false;
      await postJson("/api/restart", key, {});
      notice = "Перезапуск запрошен · ждём ответа шлюза…";
      for (let i = 0; i < 30; i++) {
        await new Promise((resolve) => setTimeout(resolve, 2000));
        try {
          const health = await probe();
          available = health.status === "ok";
          if (available && health.started_unix > before.started_unix) {
            notice = "Шлюз перезапущен и доступен.";
            restartPending = false;
            await load();
            return;
          }
        } catch {
          available = false;
        }
      }
      notice = "";
      error = available ? "Шлюз доступен, но перезапуск не подтверждён." : "Шлюз пока недоступен. Проверьте службу.";
    } catch (err) {
      notice = "";
      error = err.status === 409 ? "Этот шлюз не управляется службой. Для встроенного шлюза переоткройте приложение." : safeError(err);
    } finally {
      restarting = false;
    }
  }

  const shown = $derived((connections ?? []).filter((row) =>
    [row.provider, row.name].some((value) => (value ?? "").toLowerCase().includes(query.trim().toLowerCase())) && (!onlyProblems || needsAttention(row))));
  const selected = $derived(shown.find((row) => row.id === opened));

  /// The measured reason of a provider, in the operator's words.
  ///
  /// The reason comes from the platform's own answer (ADR-032), not from what
  /// the registry claims — so the wording says what the platform did.
  const REASON_TEXT = {
    served: "Обслуживается",
    needs_key: "Нужен ключ",
    credits_required: "Нужен баланс",
    not_served: "Не обслуживается",
    no_connection_row: "Нет подключения",
    no_web_adapter: "Нужен адаптер",
    unsupported_format: "Формат не поддержан",
    not_a_chat_api: "Не API чата",
    dead_endpoint: "Адрес недоступен",
    unknown: "Нет подтверждённого ответа",
  };

  /// The four groups the operator works with, plus the leftovers.
  const GROUPS = [
    { id: "live", label: "Обслуживается", reasons: ["served"] },
    { id: "code", label: "Нужна поддержка", reasons: ["unsupported_format", "no_web_adapter"] },
    { id: "dead", label: "Недоступен", reasons: ["dead_endpoint", "not_a_chat_api"] },
    { id: "key", label: "Нужен ключ", reasons: ["needs_key", "no_connection_row"] },
    { id: "other", label: "Прочие", reasons: ["credits_required", "not_served", "unknown"] },
  ];

  function groupOf(reason) {
    const found = GROUPS.find((group) => group.reasons.includes(reason));
    return found ? found.id : "other";
  }

  function reasonText(reason) {
    return REASON_TEXT[reason] ?? "Причина неизвестна";
  }

  /// The matrix is fetched next to the connections: both come from the
  /// gateway, the matrix just answers a different question.
  let matrixError = $state("");
  let matrixGroup = $state("all");
  let matrixQuery = $state("");
  let probingId = $state(null);

  /// Count the providers per group, ignoring the current filter.
  const groupCounts = $derived.by(() => {
    const counts = { all: (matrix ?? []).length };
    for (const group of GROUPS) counts[group.id] = 0;
    for (const row of matrix ?? []) counts[groupOf(row.reason)] += 1;
    return counts;
  });

  const matrixShown = $derived(
    (matrix ?? []).filter((row) => {
      if (matrixGroup !== "all" && groupOf(row.reason) !== matrixGroup) return false;
      const query = matrixQuery.trim().toLowerCase();
      if (!query) return true;
      return row.id.toLowerCase().includes(query) || (row.name ?? "").toLowerCase().includes(query);
    }),
  );

  /// Probe one provider again — the reason on screen is a measurement, and a
  /// measurement goes stale.
  async function probe(row) {
    if (probingId !== null || snapshots.matrix.loading) return;
    probingId = row.id;
    matrixError = "";
    try {
      await postJson(`/api/providers/${row.id}/probe`, key, {});
      await reader?.read("matrix");
    } catch (err) {
      matrixError = safeError(err);
    } finally {
      probingId = null;
    }
  }

  /// Secrets are never returned; only whether one exists.
  function credentialLabel(row) {
    if (row.has_credential) return row.auth_type === "oauth" ? "Токен есть" : "Ключ есть";
    return "Нет учётных данных";
  }

  // ── OAuth login ──────────────────────────────────────────────────────────
  const OAUTH_FALLBACK_PROVIDERS = ["codex"];
  let oauthProviders = $state([...OAUTH_FALLBACK_PROVIDERS]);
  let oauthProvider = $state("codex");
  let oauthLogin = $state(null);
  let oauthBusy = $state(false);
  let oauthError = $state("");
  let oauthNotice = $state("");
  let oauthCopyNotice = $state("");
  let oauthPollTimer = null;
  let oauthPollGeneration = 0;

  async function loadOAuthProviders() {
    let providers = [...OAUTH_FALLBACK_PROVIDERS];
    try {
      const payload = await getJson("/api/connections/oauth/providers", key);
      if (Array.isArray(payload.providers)) {
        const listed = payload.providers
          .map((provider) => (typeof provider === "string" ? provider.trim() : ""))
          .filter(Boolean);
        if (listed.length > 0) providers = listed;
      }
    } catch {
      // Keep the codex fallback when the provider list is unavailable.
    }
    oauthProviders = providers;
    if (!providers.includes(oauthProvider)) {
      oauthProvider = providers.includes("codex") ? "codex" : providers[0];
    }
  }

  $effect(() => {
    if (!key) return;
    loadOAuthProviders();
  });

  function stopOAuthPolling() {
    oauthPollGeneration += 1;
    if (oauthPollTimer !== null) {
      clearTimeout(oauthPollTimer);
      oauthPollTimer = null;
    }
  }

  $effect(() => {
    return () => stopOAuthPolling();
  });

  function scheduleOAuthPoll(login, generation, delayMs) {
    if (generation !== oauthPollGeneration) return;
    oauthPollTimer = setTimeout(() => {
      oauthPollTimer = null;
      pollOAuth(login, generation);
    }, delayMs);
  }

  async function pollOAuth(login, generation) {
    if (generation !== oauthPollGeneration) return;
    const providerPath = `/api/connections/oauth/${encodeURIComponent(login.provider)}`;
    const loginPath = `${providerPath}/${encodeURIComponent(login.login_id)}`;
    try {
      const status = await getJson(loginPath, key);
      if (generation !== oauthPollGeneration) return;
      if (!oauthLogin || oauthLogin.login_id !== login.login_id) return;
      if (status.state === "connected") {
        stopOAuthPolling();
        oauthLogin = null;
        oauthError = "";
        oauthNotice = "";
        notice = "Аккаунт OAuth подключён. Чтобы применить изменение, перезапустите шлюз.";
        restartPending = true;
        await load();
        await loadQuota();
        return;
      }
      if (status.state === "failed" || status.state === "expired" || status.state === "cancelled") {
        stopOAuthPolling();
        oauthLogin = null;
        oauthError = ({failed: "Ошибка входа через OAuth", expired: "Срок входа через OAuth истёк", cancelled: "Вход через OAuth отменён"})[status.state];
        return;
      }
      scheduleOAuthPoll(login, generation, 2000);
    } catch (err) {
      if (generation !== oauthPollGeneration) return;
      stopOAuthPolling();
      oauthLogin = null;
      oauthError = safeError(err);
    }
  }

  async function startOAuth() {
    if (oauthBusy || oauthLogin) return;
    const provider = oauthProvider;
    stopOAuthPolling();
    const generation = oauthPollGeneration;
    oauthBusy = true;
    oauthError = "";
    oauthNotice = "";
    oauthCopyNotice = "";
    try {
      const started = await postJson(
        `/api/connections/oauth/${encodeURIComponent(provider)}/start`,
        key,
        { method: "browser", name: "" },
      );
      if (generation !== oauthPollGeneration) return;
      if (!started?.login_id) throw new Error("Шлюз не подтвердил запуск входа через OAuth.");
      const login = {
        provider,
        login_id: started.login_id,
        method: started.method ?? "browser",
        auth_url: started.auth_url ?? "",
        user_code: started.user_code ?? "",
        verification_uri: started.verification_uri ?? "",
        expires_at: started.expires_at ?? "",
      };
      oauthLogin = login;
      oauthNotice =
        "Скопируйте ссылку и завершите вход в браузере. Ничего не открывается автоматически.";
      scheduleOAuthPoll(login, generation, 0);
    } catch (err) {
      if (generation !== oauthPollGeneration) return;
      oauthError = safeError(err);
    } finally {
      oauthBusy = false;
    }
  }

  async function cancelOAuth() {
    const login = oauthLogin;
    if (!login || oauthBusy) return;
    oauthBusy = true;
    oauthError = "";
    oauthCopyNotice = "";
    const providerPath = `/api/connections/oauth/${encodeURIComponent(login.provider)}`;
    const loginPath = `${providerPath}/${encodeURIComponent(login.login_id)}`;
    try {
      await postJson(`${loginPath}/cancel`, key, {});
      stopOAuthPolling();
      oauthLogin = null;
      oauthNotice = "Вход через OAuth отменён.";
    } catch (err) {
      oauthError = safeError(err);
    } finally {
      oauthBusy = false;
    }
  }

  async function copyOAuthLink() {
    const value = oauthLogin?.auth_url || oauthLogin?.verification_uri || "";
    if (!value) {
      oauthError = "Нет ссылки для копирования.";
      return;
    }
    oauthError = "";
    try {
      await navigator.clipboard.writeText(value);
      oauthCopyNotice = "Скопировано.";
    } catch {
      oauthCopyNotice = "";
      oauthError = "Буфер обмена недоступен. Выделите ссылку и скопируйте вручную.";
    }
  }
</script>

<svelte:head><title>Провайдеры · Heterion Router</title></svelte:head>
<h1>Провайдеры</h1>
<p class="sub">Подключения и доступность площадок — разные сведения.</p>
<div class="toolbar" role="group" aria-label="Разделы провайдеров">
  <button class="choice" aria-pressed={tab === "connections"} onclick={() => switchTab("connections")}>Подключения</button>
  <button class="choice" aria-pressed={tab === "matrix"} onclick={() => switchTab("matrix")}>Реестр</button>
</div>
{#if error}<p class="error" role="alert">{error}</p>{/if}
{#if notice}<p class="notice" role="status">{notice}</p>{/if}
{#if restartPending}<button class="primary" disabled={restarting} onclick={restartNow}>{restarting ? "Перезапускаем…" : "Перезапустить шлюз"}</button>{/if}

{#if tab === "connections"}
  <div class="toolbar" role="group" aria-label="Снимки подключений">
    <button disabled={Boolean(snapshots.connections.loading)} onclick={load}>Прочитать подключения</button>
    <button disabled={Boolean(snapshots.accounts.loading)} onclick={loadQuota}>Прочитать квоты</button>
  </div>
  <p class="muted" role="status">Подключения: {stamp(snapshots.connections)}</p>
  <p class="muted" role="status">Квоты аккаунтов: {stamp(snapshots.accounts)}</p>
  <div class="toolbar">
    <input type="search" aria-label="Найти провайдера или подключение" placeholder="Найти провайдера или подключение" bind:this={connectionInput} bind:value={query} oninput={() => { if (list) list.scrollTop = 0; }} />
    <label><input type="checkbox" bind:checked={onlyProblems} onchange={() => { if (list) list.scrollTop = 0; }} /> Только проблемы</label>
    <span class="muted">{shown.length} / {connections?.length ?? 0}</span>
  </div>
  {#if selected}
    {@const account = quotaFor(selected)}
    {@const reading = account?.reading}
    <!-- svelte-ignore a11y_no_noninteractive_element_interactions (Escape returns focus to the row from detail controls.) -->
    <section class="account-detail" aria-label="Подробности подключения" tabindex="-1" bind:this={detail} onkeydown={(e) => { if (e.key === "Escape") { e.stopPropagation(); select(selected.id); } }}>
      <div class="toolbar"><h2>{selected.name || "Без названия"}</h2><button onclick={() => select(selected.id)}>Свернуть</button></div>
      <p>Площадка: {selected.servable ? "есть бэкенд" : "нет бэкенда"} · {stateOf(selected)}</p>
      <p>Авторизация: {selected.auth_type || "Нет данных"} · {credentialLabel(selected)} · Срок: {fmtTime(selected.expires_at)}</p>
      <p>{authExpired(selected) ? "Авторизация истекла" : selected.last_error ? "Зафиксирован сбой подключения" : "Нет сведений о сбое подключения"}</p>
      <p>Квота аккаунта: {quotaState(account)} · Измерено: {fmtTime(reading?.checked_at)}</p>
      <p>{shortName(selected.provider)}: {percentage(reading?.short_remaining_pct)} · Сброс: {fmtTime(reading?.short_reset_at)}</p>
      <p>Неделя: {percentage(reading?.weekly_remaining_pct)} · Сброс: {fmtTime(reading?.weekly_reset_at)}</p>
      <div class="toolbar">
        <button disabled={savingId !== null} onclick={() => save(selected, {is_active: !selected.is_active})}>{selected.is_active ? "Отключить" : "Включить"}</button>
        <span class="muted">{restartPending ? "Чтобы применить изменения, перезапустите шлюз" : "Изменение активности требует перезапуска шлюза"}</span>
      </div>
      <div class="toolbar">
        <span class="mono">Приоритет: {selected.priority}</span>
        <button aria-label="Уменьшить приоритет" disabled={savingId !== null} onclick={() => save(selected, {priority: selected.priority - 1})}>−</button>
        <button aria-label="Увеличить приоритет" disabled={savingId !== null} onclick={() => save(selected, {priority: selected.priority + 1})}>+</button>
      </div>
    </section>
  {/if}
  <div class="rows" bind:this={list}>
    {#each shown as row (row.id)}
      {@const account = quotaFor(row)}
      <button class="account-row" aria-expanded={opened === row.id} onclick={() => select(row.id)}>
        <span>{row.name || "Без названия"}</span><span class="mono">{row.provider}</span><span>{stateOf(row)}</span>
        <span>{#if account?.reading}{shortName(row.provider)}: {percentage(account.reading.short_remaining_pct)} · Неделя: {percentage(account.reading.weekly_remaining_pct)}{account.status === "stale" ? " · Устарело" : ""}{:else}{quotaState(account)}{/if}</span>
      </button>
    {/each}
  </div>
  {#if connections && !shown.length}<p class="muted">{connections.length === 0 ? "Нет подключений" : "Нет совпадений · очистите поиск или измените фильтр"}</p>{/if}

<h2>Вход через OAuth</h2>
<p class="sub">
  Ссылка открывается вручную. После завершения входа перезапустите шлюз.
</p>

{#if oauthError}<div class="error">{oauthError}</div>{/if}
{#if oauthNotice}<div class="notice">{oauthNotice}</div>{/if}

<div class="toolbar">
  <label>
    Провайдер
    <select bind:value={oauthProvider} disabled={oauthBusy || Boolean(oauthLogin)}>
      {#each oauthProviders as provider}
        <option value={provider}>{provider}</option>
      {/each}
    </select>
  </label>
  {#if oauthLogin}
    <button disabled={oauthBusy} onclick={cancelOAuth}>
      {oauthBusy ? "Отменяем…" : "Отменить вход"}
    </button>
    <span class="muted">Ожидаем вход…</span>
  {:else}
    <button class="primary" disabled={oauthBusy || !oauthProvider} onclick={startOAuth}>
      {oauthBusy ? "Начинаем…" : `Войти через ${oauthProvider}`}
    </button>
  {/if}
</div>

{#if oauthLogin}
  <div class="card row-gap" style="max-width: 820px">
    {#if oauthLogin.auth_url}
      <label class="row-gap">
        <span class="muted">Ссылка OAuth · скопируйте вручную</span>
        <input
          class="mono"
          style="width:100%"
          readonly
          value={oauthLogin.auth_url}
          onfocus={(event) => event.currentTarget.select()}
        />
      </label>
    {:else if oauthLogin.verification_uri}
      <label class="row-gap">
        <span class="muted">Ссылка подтверждения · скопируйте вручную</span>
        <input
          class="mono"
          style="width:100%"
          readonly
          value={oauthLogin.verification_uri}
          onfocus={(event) => event.currentTarget.select()}
        />
      </label>
    {/if}
    {#if oauthLogin.user_code}
      <div>Код: <code>{oauthLogin.user_code}</code></div>
    {/if}
    {#if oauthLogin.auth_url || oauthLogin.verification_uri}
      <div class="toolbar" style="margin:0">
        <button onclick={copyOAuthLink}>Скопировать ссылку</button>
        {#if oauthCopyNotice}<span class="muted">{oauthCopyNotice}</span>{/if}
      </div>
    {:else}
      <p class="muted">Шлюз не вернул ссылку для входа.</p>
    {/if}
    {#if oauthLogin.expires_at}
      <div class="mono muted">Действует до {fmtTime(oauthLogin.expires_at)}</div>
    {/if}
  </div>
{/if}

{:else}
  <h2>Реестр</h2>
  <p class="sub">Реестр описывает площадку, а не авторизацию отдельного аккаунта.</p>
  {#if matrixError}<p class="error" role="alert">{matrixError}</p>{/if}
  <p class="muted" role="status">{stamp(snapshots.matrix)}</p>
  <button disabled={Boolean(snapshots.matrix.loading)} onclick={loadMatrix}>Прочитать реестр</button>
  <div class="toolbar">
    {#each [{id: "all", label: "Все"}, ...GROUPS] as group (group.id)}
      <button class="choice" aria-pressed={matrixGroup === group.id} onclick={() => { matrixGroup = group.id; if (list) list.scrollTop = 0; }}>{group.label} {groupCounts[group.id]}</button>
    {/each}
    <input type="search" aria-label="Найти площадку" placeholder="Найти площадку" bind:value={matrixQuery} oninput={() => { if (list) list.scrollTop = 0; }} />
  </div>
  <div class="rows" bind:this={list}>
    {#each matrixShown as row (row.id)}
      <div class="registry-row">
        <div><strong class="mono">{row.id}</strong> · {row.name ?? "—"}<br /><span class="muted">{row.format || "Нет формата"} · Моделей: {row.models}</span></div>
        <div>{reasonText(row.reason)}<br /><span class="muted">Проба: {row.last_probe ? (row.last_probe.status ?? "—") + " · " + fmtTime(row.last_probe.at) + (row.last_probe.stale ? " (старая, на статус не влияет)" : " (свежая)") : "не проводилась"}</span><br /><span class="muted">Аккаунты: {row.accounts?.active ?? 0} активных из {row.accounts?.total ?? 0}{row.accounts?.last_success_at ? " · последний успех: " + fmtTime(row.accounts.last_success_at) : ""}</span></div>
        <button disabled={probingId !== null || Boolean(snapshots.matrix.loading)} onclick={() => probe(row)}>{probingId === row.id ? "Проверяем…" : "Проверить"}</button>
      </div>
    {/each}
  </div>
  {#if matrix && !matrixShown.length}<p class="muted">Нет совпадений · очистите поиск или измените группу</p>{/if}
{/if}

<style>
  .choice { border-color: transparent; background: transparent; }
  .choice[aria-pressed="true"] { border-block-end: 2px solid var(--paper); }
  .rows { max-block-size: 22rem; overflow-y: auto; overflow-anchor: none; padding: 4px; }
  .account-row, .registry-row { display: grid; width: 100%; gap: .75rem; align-items: center; padding: .5rem; border: 0; border-block-end: 1px solid var(--rule); text-align: start; overflow-wrap: anywhere; }
  .account-row { grid-template-columns: minmax(0, 1fr) minmax(5rem, .7fr) minmax(7rem, 1fr) minmax(9rem, 1.4fr); background: transparent; }
  .account-row[aria-expanded="true"] { background: var(--selected); box-shadow: inset 2px 0 var(--paper); }
  .registry-row { grid-template-columns: minmax(0, 1fr) minmax(0, 1.5fr) auto; }
  .account-detail { background: var(--raised); padding: .75rem; margin-block: .5rem; overflow-wrap: anywhere; }
  .account-detail:focus { outline: 2px solid var(--paper); outline-offset: 2px; }
  .account-detail p { margin-block: .3rem; }
  @media (max-width: 46em) {
    .account-row { grid-template-columns: repeat(2, minmax(0, 1fr)); }
    .registry-row { grid-template-columns: minmax(0, 1fr) auto; }
    .registry-row > :nth-child(2) { grid-row: 2; grid-column: span 2; }
  }
</style>
