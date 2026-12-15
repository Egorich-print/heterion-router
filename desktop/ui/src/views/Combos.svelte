<script>
  import { getJson, patchJson } from "../api.js";

  let { key } = $props();
  let combos = $state(null);
  let error = $state("");
  let notice = $state("");
  let hideHealthy = $state(false);
  let saving = $state(false);
  let editingId = $state(null);
  let draftName = $state("");
  let draftOrder = $state(0);
  let draftHidden = $state(false);
  let draftStrategy = $state("priority");
  let draftModels = $state([]);
  let addProvider = $state("");
  let addModel = $state("");
  let addWeight = $state(50);
  let rowSequence = 0;

  async function load() {
    try {
      const payload = await getJson("/api/combos", key);
      combos = payload.combos;
      error = "";
    } catch (err) {
      error = err.message;
    }
  }

  $effect(() => {
    if (!key) return;
    load();
  });

  async function save(id, patch) {
    saving = true;
    error = "";
    notice = "";
    try {
      const updated = await patchJson(`/api/combos/${id}`, key, patch);
      notice = `Сохранено «${updated.name}». Маршрутизация использует новое определение сразу.`;
      editingId = null;
      await load();
    } catch (err) {
      error = err.message;
    } finally {
      saving = false;
    }
  }

  function startEdit(combo) {
    editingId = combo.id;
    draftName = combo.name;
    draftOrder = combo.sort_order;
    draftHidden = combo.is_hidden;
    draftStrategy = combo.strategy || "priority";
    draftModels = combo.entries.map((entry, index) => ({
      localKey: entry.id || `entry-${index}`,
      id: entry.id ?? "",
      provider: entry.provider,
      model: entry.model,
      weight: entry.weight ?? 0,
    }));
    addProvider = "";
    addModel = "";
    addWeight = 50;
    notice = "";
    error = "";
  }

  const clampWeight = (value) => Math.min(100, Math.max(0, Number(value) || 0));

  function bumpWeight(index, delta) {
    const row = draftModels[index];
    draftModels[index] = { ...row, weight: clampWeight(row.weight + delta) };
  }

  function removeModel(index) {
    draftModels = draftModels.filter((_, j) => j !== index);
  }

  function moveModel(index, delta) {
    const target = index + delta;
    if (index < 0 || index >= draftModels.length || target < 0 || target >= draftModels.length) return;
    const next = draftModels.slice();
    [next[index], next[target]] = [next[target], next[index]];
    draftModels = next;
  }

  function moveKey(event, index) {
    const delta = event.key === "ArrowUp" ? -1 : event.key === "ArrowDown" ? 1 : 0;
    if (!delta) return;
    event.preventDefault();
    event.stopPropagation();
    moveModel(index, delta);
  }

  function reorderKeydown(event, index) {
    if (!event.altKey) return;
    moveKey(event, index);
  }

  function reorderButtonKeydown(event, index) {
    moveKey(event, index);
  }

  function addModelRow() {
    const provider = addProvider.trim();
    let bare = addModel.trim();
    if (!provider || !bare) return;
    // Paste convenience: "groq/openai/gpt-oss-20b" with provider "groq"
    // means the bare id "openai/gpt-oss-20b". The server joins verbatim,
    // so only the add form strips — saved rows always round-trip untouched.
    if (bare.startsWith(`${provider}/`)) bare = bare.slice(provider.length + 1);
    if (!bare) return;
    rowSequence += 1;
    draftModels = [
      ...draftModels,
      { localKey: `draft-new-${rowSequence}`, id: "", provider, model: bare, weight: clampWeight(addWeight) },
    ];
    addProvider = "";
    addModel = "";
    addWeight = 50;
  }

  function saveFull(combo) {
    save(combo.id, {
      name: draftName.trim(),
      sort_order: Number(draftOrder),
      is_hidden: draftHidden,
      strategy: draftStrategy,
      models: draftModels.map((row) => ({
        id: row.id || null,
        provider: row.provider,
        model: row.model,
        weight: row.weight,
      })),
    });
  }

  function entryCondition(entry) {
    if (!entry.servable) return "Пропуск: нет доступного бэкенда";
    if ((entry.weight ?? 0) <= 0) return "Резерв: вес 0, после взвешенных";
    return "Переход: участвует в распределении по весу";
  }

  const shown = $derived(
    (combos ?? []).filter(
      (combo) => !hideHealthy || combo.servable_entries !== combo.total_entries,
    ),
  );
</script>

<svelte:head><title>Комбинации · Heterion Router</title></svelte:head>
<h1>Комбинации</h1>
<p class="sub">
  Каждая запись проверяется по правилу маршрутизации самого шлюза — видно, что он действительно попробует. Необслуживаемая запись не имеет активного подключения или исполнителя у провайдера. Все изменения, включая список моделей, применяются сразу, без перезапуска.
</p>
<p class="sub legend">
  <strong>Порядок переходов.</strong> Записи перебираются в порядке списка; взвешенные записи (вес больше 0) распределяются по весу, вес 0 остаётся резервом после них. Запись без доступного бэкенда пропускается; если пропущены все, шлюз использует обычный маршрут по prefix.
</p>

{#if error}<div class="error" role="alert">{error}</div>{/if}
{#if notice}<div class="notice" role="status">{notice}</div>{/if}

<div class="toolbar">
  <label><input type="checkbox" bind:checked={hideHealthy} /> Скрыть полностью здоровые комбинации</label>
</div>

{#if combos}
  {#each shown as combo (combo.id)}
    <section class="combo" aria-labelledby={`combo-${combo.id}`}>
      <h2 id={`combo-${combo.id}`}>
        <span class="combo-name">{combo.name}</span>
        <span class="tag">{combo.servable_entries}/{combo.total_entries} обслуживается</span>
        <span class="tag mono">{combo.strategy}</span>
        {#if combo.is_hidden}<span class="tag">скрыта</span>{/if}
        <span class="tag">порядок комбо {combo.sort_order}</span>
        {#if editingId === combo.id}
          <button type="button" class="act" disabled={saving} onclick={() => (editingId = null)}>отмена</button>
        {:else}
          <button type="button" class="act" disabled={saving} onclick={() => startEdit(combo)}>редактировать</button>
          <button
            type="button"
            class="act"
            disabled={saving}
            title={combo.is_hidden ? "Показывать это комбо клиентам" : "Скрыть это комбо от клиентов"}
            onclick={() => save(combo.id, { is_hidden: !combo.is_hidden })}
          >
            {combo.is_hidden ? "показать" : "скрыть"}
          </button>
        {/if}
      </h2>

      {#if editingId === combo.id}
        <div class="toolbar edit-meta">
          <label>
            Название
            <input bind:value={draftName} maxlength="64" />
          </label>
          <label>
            Порядок комбо
            <input type="number" bind:value={draftOrder} />
          </label>
          <label>
            Стратегия
            <select bind:value={draftStrategy}>
              <option value="priority">priority</option>
              <option value="auto">auto</option>
            </select>
          </label>
          <label><input type="checkbox" bind:checked={draftHidden} /> скрыта</label>
        </div>
        <p class="sub edit-hint">
          Порядок перехода меняется кнопками ↑/↓ (Tab до кнопки и Enter, либо ↑/↓ на кнопке; Alt+↑/↓ в строке). После сохранения и повторного чтения порядок совпадает; ошибка не стирает правки.
        </p>
        <!-- svelte-ignore a11y_no_noninteractive_tabindex (scrollable region is keyboard focusable.) -->
        <div class="table-wrap" role="region" aria-label={`Редактирование переходов ${combo.name}`} tabindex="0">
          <table class="draft-table">
            <thead>
              <tr><th scope="col" class="num">№</th><th scope="col">Провайдер / модель</th><th scope="col">Вес</th><th scope="col">Порядок перехода</th><th scope="col">Удалить</th></tr>
            </thead>
            <tbody>
              {#each draftModels as row, i (row.localKey)}
                <tr onkeydown={(event) => reorderKeydown(event, i)}>
                  <td class="num mono">{i + 1}</td>
                  <td class="mono"><bdi>{row.provider}/{row.model}</bdi></td>
                  <td class="mono weight-cell">
                    <button type="button" class="act small" disabled={saving} title="−5" aria-label={`Уменьшить вес ${row.provider}/${row.model} на 5`} onclick={() => bumpWeight(i, -5)}>−</button>
                    <span class="weight-value">{row.weight}</span>
                    <button type="button" class="act small" disabled={saving} title="+5" aria-label={`Увеличить вес ${row.provider}/${row.model} на 5`} onclick={() => bumpWeight(i, 5)}>+</button>
                  </td>
                  <td class="order-cell">
                    <button type="button" class="act small move" disabled={saving || i === 0} aria-label={`Переместить ${row.provider}/${row.model} выше`} onclick={() => moveModel(i, -1)} onkeydown={(event) => reorderButtonKeydown(event, i)}>↑</button>
                    <button type="button" class="act small move" disabled={saving || i === draftModels.length - 1} aria-label={`Переместить ${row.provider}/${row.model} ниже`} onclick={() => moveModel(i, 1)} onkeydown={(event) => reorderButtonKeydown(event, i)}>↓</button>
                  </td>
                  <td><button type="button" class="act small" disabled={saving} title="Удалить из комбо" aria-label={`Удалить ${row.provider}/${row.model} из комбо`} onclick={() => removeModel(i)}>✕</button></td>
                </tr>
              {/each}
              <tr class="add-row">
                <td></td>
                <td>
                  <div class="add-fields">
                    <input placeholder="провайдер" aria-label="Провайдер новой записи" bind:value={addProvider} maxlength="48" />
                    <input placeholder="ID модели" aria-label="ID модели новой записи" bind:value={addModel} maxlength="128" />
                  </div>
                </td>
                <td><input class="weight-input" type="number" min="0" max="100" aria-label="Вес новой записи" bind:value={addWeight} /></td>
                <td></td>
                <td><button type="button" class="act" disabled={saving || !addProvider.trim() || !addModel.trim()} onclick={addModelRow}>добавить</button></td>
              </tr>
            </tbody>
          </table>
        </div>
        <div class="toolbar">
          <button
            class="primary"
            disabled={saving || !draftName.trim() || draftModels.length === 0}
            onclick={() => saveFull(combo)}
          >
            {saving ? "сохранение…" : "Сохранить комбо"}
          </button>
          {#if draftModels.length === 0}
            <span class="muted">В комбо должна быть хотя бы одна модель.</span>
          {/if}
        </div>
      {/if}

      {#if combo.entries.length === 0}
        <p class="muted">У комбо нет переходов.</p>
      {:else}
        <!-- svelte-ignore a11y_no_noninteractive_tabindex (scrollable region is keyboard focusable.) -->
        <div class="table-wrap" role="region" aria-label={`Порядок переходов ${combo.name}`} tabindex="0">
          <table class="entries-table">
            <thead>
              <tr>
                <th scope="col" class="num">Порядок</th>
                <th scope="col">Провайдер</th>
                <th scope="col">Модель</th>
                <th scope="col" class="num">Вес</th>
                <th scope="col">Бэкенд</th>
                <th scope="col">Переход / пропуск</th>
              </tr>
            </thead>
            <tbody>
              {#each combo.entries as entry, index (entry.id || `${entry.provider}/${entry.model}/${index}`)}
                <tr class:skipped={!entry.servable}>
                  <td class="num mono">{index + 1}</td>
                  <td class="mono"><bdi>{entry.provider}</bdi></td>
                  <td class="mono"><bdi>{entry.model}</bdi></td>
                  <td class="num mono">{entry.weight}</td>
                  <td class="mono muted">{entry.backend ?? "—"}</td>
                  <td class="condition">{entryCondition(entry)}</td>
                </tr>
              {/each}
            </tbody>
          </table>
        </div>
        {#if combo.total_entries > 0 && combo.servable_entries === 0}
          <p class="sub combo-note">Все переходы пропущены — шлюз использует обычный маршрут по prefix.</p>
        {/if}
      {/if}
    </section>
  {/each}
  {#if shown.length === 0}
    <p class="muted">Нечего показать.</p>
  {/if}
{:else if !error}
  <p class="muted">Загрузка…</p>
{/if}

<style>
  .legend { margin-top: -.5rem; }
  .combo { margin-top: 1rem; }
  .combo h2 {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: .5rem;
    margin: 0 0 .5rem;
    font-size: 1rem;
    line-height: 1.375rem;
  }
  .combo-name { font-weight: 600; }
  .tag.mono { font-family: ui-monospace, SFMono-Regular, Menlo, monospace; }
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
  .act.small { min-height: 1.5rem; padding: .125rem .5rem; }
  .act.move { min-width: 1.75rem; }
  .edit-meta { margin-bottom: .5rem; }
  .edit-hint { margin: -.25rem 0 .5rem; }
  .table-wrap { overflow-x: auto; }
  .draft-table, .entries-table { min-width: 44rem; }
  .num { text-align: right; font-variant-numeric: tabular-nums; }
  .weight-cell, .order-cell { white-space: nowrap; }
  .weight-value { display: inline-block; min-width: 2.5rem; text-align: center; }
  .add-fields { display: flex; flex-wrap: wrap; gap: .375rem; }
  .add-fields input { min-width: 7rem; flex: 1 1 7rem; }
  .weight-input { width: 5rem; }
  .condition { color: var(--paper); }
  .skipped .condition { color: var(--muted); }
  .combo-note { margin: .25rem 0 0; }
</style>
