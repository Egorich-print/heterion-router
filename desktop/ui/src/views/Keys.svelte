<script>
  import { tick } from "svelte";
  import { getJson, postJson } from "../api.js";

  let { key } = $props();
  let rows = $state(null);
  let error = $state("");
  let notice = $state("");
  let busy = $state(false);
  let draftName = $state("");
  /// The freshly issued secret — shown once, never refetched.
  let freshSecret = $state(null);
  /// The key waiting for a revocation confirmation.
  let pendingRevoke = $state(null);
  let revokeTrigger = null;
  let cancelButton = $state(null);

  async function load() {
    try {
      const payload = await getJson("/api/keys", key);
      rows = payload.keys;
      error = payload.error ?? "";
    } catch (err) {
      error = err.message;
    }
  }

  $effect(() => {
    if (!key) return;
    load();
  });

  async function create(event) {
    event.preventDefault();
    busy = true;
    error = "";
    notice = "";
    try {
      const created = await postJson("/api/keys", key, { name: draftName.trim() });
      freshSecret = created;
      draftName = "";
      await load();
    } catch (err) {
      error = err.message;
    } finally {
      busy = false;
    }
  }

  async function setRevoked(row, revoked) {
    busy = true;
    error = "";
    notice = "";
    freshSecret = null;
    pendingRevoke = null;
    try {
      const updated = await postJson(
        `/api/keys/${row.id}/${revoked ? "revoke" : "restore"}`,
        key,
        {},
      );
      if (revoked) {
        const when = shortTime(updated.revoked_at) || "сейчас";
        notice = `Ключ отозван: ${when}${updated.revoked_at ? " UTC" : ""}. Он уже перестал работать.`;
      } else {
        notice = "Ключ восстановлен.";
      }
      await load();
    } catch (err) {
      error = err.message;
    } finally {
      busy = false;
    }
  }

  async function askRevoke(row, event) {
    revokeTrigger = event.currentTarget;
    pendingRevoke = row;
    await tick();
    cancelButton?.focus();
  }

  function closeConfirm(focusBack = false) {
    const target = revokeTrigger;
    pendingRevoke = null;
    if (focusBack) {
      tick().then(() => {
        if (target?.isConnected) target.focus();
      });
    }
  }

  function confirmKeydown(event) {
    if (event.key === "Escape") {
      event.preventDefault();
      event.stopPropagation();
      closeConfirm(true);
    }
  }

  async function copySecret() {
    try {
      await navigator.clipboard.writeText(freshSecret.key);
      notice = "Скопировано в буфер обмена.";
    } catch {
      error = "Буфер обмена недоступен — выделите ключ и скопируйте вручную.";
    }
  }

  const shortTime = (value) => (value ?? "").replace("T", " ").replace(/\.\d+Z?$/, "");

  function prefixLabel(row) {
    if (row.encrypted) return "enc:v1…";
    return row.prefix ? `${row.prefix}…` : "…";
  }

  function statusInfo(row) {
    if (row.revoked) return { label: "отозван", cls: "bad" };
    if (row.encrypted) return { label: "старый формат", cls: "warn" };
    if (!row.is_active) return { label: "выключен", cls: "neutral" };
    return { label: "активен", cls: "neutral" };
  }
</script>

<svelte:head><title>Ключи · Heterion Router</title></svelte:head>
<h1>Ключи</h1>
<p class="sub">
  Ключи оператора этого шлюза. В списке только префиксы — полный секрет показывается
  <strong>один раз</strong>, сразу после создания. Отзыв действует немедленно, перезапуск не нужен.
</p>

{#if error}<div class="error" role="alert">{error}</div>{/if}
{#if notice}<div class="notice" role="status">{notice}</div>{/if}

{#if freshSecret}
  <section class="notice secret-panel" aria-labelledby="fresh-key-heading">
    <h2 id="fresh-key-heading">Новый ключ {freshSecret.name} ({freshSecret.prefix}…)</h2>
    <p>{freshSecret.warning || "Скопируйте ключ сейчас — шлюз больше его не покажет."}</p>
    <dl class="meta-grid">
      <div><dt>Имя</dt><dd>{freshSecret.name}</dd></div>
      <div><dt>Область действия</dt><dd class="muted">не возвращается ответом API</dd></div>
      <div><dt>Префикс</dt><dd class="mono">{freshSecret.prefix}…</dd></div>
    </dl>
    <pre class="reply secret" aria-label="Одноразовый секрет ключа">{freshSecret.key}</pre>
    <p class="muted">Показывается один раз. Секрет не сохраняется в браузере — скопируйте его сейчас.</p>
    <div class="toolbar secret-actions">
      <button type="button" class="primary" onclick={copySecret}>Скопировать</button>
      <button type="button" class="act" onclick={() => (freshSecret = null)}>Я сохранил</button>
    </div>
  </section>
{/if}

<form class="toolbar" onsubmit={create}>
  <label>
    Имя нового ключа
    <input bind:value={draftName} maxlength="64" placeholder="например, laptop" />
  </label>
  <button class="primary" type="submit" disabled={busy || !draftName.trim()}>Выпустить ключ</button>
</form>

{#if rows}
  <!-- svelte-ignore a11y_no_noninteractive_tabindex (scrollable region is keyboard focusable.) -->
  <div class="table-wrap" role="region" aria-label="Ключи оператора" tabindex="0">
    <table class="keys-table">
      <thead>
        <tr>
          <th scope="col">Имя</th>
          <th scope="col">Область действия</th>
          <th scope="col">Префикс</th>
          <th scope="col">Статус</th>
          <th scope="col">Создан (UTC)</th>
          <th scope="col">Использован (UTC)</th>
          <th scope="col">Действия</th>
        </tr>
      </thead>
      <tbody>
        {#each rows as row (row.id)}
          {@const info = statusInfo(row)}
          <tr>
            <td>
              {row.name}
              {#if row.id}<div class="mono muted id-line"><bdi>{row.id}</bdi></div>{/if}
            </td>
            <td class="scope muted">не указана в /api/keys</td>
            <td class="mono">{prefixLabel(row)}</td>
            <td>
              <span class="tag {info.cls}">{info.label}</span>
              {#if row.revoked_at}<div class="muted stamp">отозван: {shortTime(row.revoked_at)} UTC</div>{/if}
              {#if row.expires_at}<div class="muted stamp">истекает: {shortTime(row.expires_at)} UTC</div>{/if}
            </td>
            <td class="mono muted">{shortTime(row.created_at) || "—"}</td>
            <td class="mono muted">{shortTime(row.last_used_at) || "—"}</td>
            <td class="actions">
              {#if !row.encrypted}
                {#if row.revoked}
                  <button type="button" class="act" disabled={busy} onclick={() => setRevoked(row, false)}>восстановить</button>
                {:else}
                  <button type="button" class="act danger" disabled={busy} onclick={(event) => askRevoke(row, event)}>отозвать</button>
                {/if}
              {:else}
                <span class="muted">—</span>
              {/if}
            </td>
          </tr>
          {#if pendingRevoke?.id === row.id}
            <tr class="confirm-row">
              <td colspan="7">
                <div class="confirm" role="alertdialog" aria-label="Подтверждение отзыва ключа" tabindex="-1" onkeydown={confirmKeydown}>
                  <p>Отозвать ключ «{row.name}»? Клиенты с ним сразу начнут получать 401.</p>
                  <div class="toolbar confirm-actions">
                    <button type="button" class="danger" disabled={busy} onclick={() => setRevoked(row, true)}>Отозвать</button>
                    <button type="button" class="act" bind:this={cancelButton} onclick={() => closeConfirm(true)}>Отмена</button>
                  </div>
                </div>
              </td>
            </tr>
          {/if}
        {/each}
      </tbody>
    </table>
  </div>
  {#if rows.length === 0}
    <p class="muted">Ключей ещё нет — выпустите первый выше.</p>
  {/if}
{:else if !error}
  <p class="muted">Загрузка…</p>
{/if}

<p class="sub">
  GET /api/keys возвращает имя, префикс, состояние и времена; область действия и ограничения ключа эндпоинт не отдаёт. В списке и диагностике только префиксы — полный секрет показывается один раз сразу после выпуска.
</p>

<style>
  .secret-panel {
    border: 1px solid var(--rule);
    border-inline-start: 2px solid var(--paper);
    background: var(--raised);
  }
  .secret-panel h2 { margin: 0 0 .25rem; font-size: .875rem; }
  .secret-panel p { margin: .25rem 0; }
  .secret-panel .secret { user-select: all; }
  .meta-grid {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(10rem, 1fr));
    gap: .25rem .75rem;
    margin: .5rem 0;
  }
  .meta-grid div { min-width: 0; }
  .meta-grid dt { color: var(--muted); font-size: .75rem; line-height: 1rem; }
  .meta-grid dd { margin: .125rem 0 0; overflow-wrap: anywhere; }
  .secret-actions { margin: .5rem 0 0; }
  .table-wrap { overflow-x: auto; }
  .keys-table { min-width: 62rem; }
  .act {
    min-height: 2rem;
    padding: .25rem .6rem;
    border: 1px solid var(--control);
    border-radius: var(--radius);
    background: var(--raised);
    color: var(--paper);
    font: inherit;
    font-size: .75rem;
    line-height: 1rem;
    cursor: pointer;
  }
  .act:hover { background: var(--selected); }
  .act:disabled { border-color: var(--rule); color: var(--muted); cursor: default; }
  .act.danger, .danger {
    border: 1px solid var(--failure);
    border-radius: var(--radius);
    background: var(--raised);
    color: var(--failure);
    font: inherit;
    cursor: pointer;
  }
  .act.danger { min-height: 2rem; padding: .25rem .6rem; font-size: .75rem; line-height: 1rem; }
  .danger {
    min-height: var(--row-height);
    padding: .25rem .75rem;
    font-size: .875rem;
    font-weight: 600;
  }
  .danger:hover { background: var(--selected); }
  .danger:disabled { border-color: var(--rule); color: var(--muted); cursor: default; }
  .scope { font-size: .75rem; line-height: 1rem; }
  .id-line { overflow-wrap: anywhere; }
  .stamp { font-size: .6875rem; line-height: 1rem; font-variant-numeric: tabular-nums; }
  .actions { white-space: nowrap; }
  .tag.neutral { color: var(--muted); }
  .confirm-row td { padding: .5rem; background: var(--bg); }
  .confirm {
    display: flex;
    flex-direction: column;
    gap: .5rem;
    padding: .75rem;
    border: 1px solid var(--failure);
    border-radius: var(--radius);
    background: var(--raised);
  }
  .confirm p { margin: 0; }
  .confirm-actions { margin: 0; }
</style>
