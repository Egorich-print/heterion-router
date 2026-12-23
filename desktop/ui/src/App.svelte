<script>
  import { apiBase, loadKey, saveKey } from "./api.js";
  import Overview from "./views/Overview.svelte";
  import Combos from "./views/Combos.svelte";
  import Providers from "./views/Providers.svelte";
  import Keys from "./views/Keys.svelte";
  import Usage from "./views/Usage.svelte";
  import ModelsLimits from "./views/ModelsLimits.svelte";
  import Logs from "./views/Logs.svelte";
  import Playground from "./views/Playground.svelte";

  const NAV = [
    ["Работа", [
      ["overview", "Обзор", Overview],
    ]],
    ["Настройка", [
      ["combos", "Комбинации", Combos],
      ["providers", "Провайдеры", Providers],
      ["models-limits", "Модели и лимиты", ModelsLimits],
      ["keys", "Ключи", Keys],
    ]],
    ["Диагностика", [
      ["usage", "Использование", Usage],
      ["logs", "Журнал", Logs],
      ["playground", "Проверка запроса", Playground],
    ]],
  ];
  const TABS = NAV.flatMap(([, items]) => items);

  let tab = $state("overview");
  let usageDays = $state(7);
  let key = $state(loadKey());
  let draft = $state("");
  let health = $state(null);
  let connectionTarget = $state(null);

  // Svelte 5 renders a component held in a capitalised variable directly.
  const View = $derived(TABS.find(([id]) => id === tab)?.[2] ?? Overview);

  $effect(() => {
    let cancelled = false;
    fetch(`${apiBase()}/healthz`)
      .then((res) => res.json())
      .then((data) => {
        if (!cancelled) health = data;
      })
      .catch(() => {
        if (!cancelled) health = { status: "unreachable" };
      });
    return () => {
      cancelled = true;
    };
  });

  $effect(() => {
    const expire = (event) => { if (event.detail === key) signOut(); };
    window.addEventListener("heterion-session-expired", expire);
    return () => window.removeEventListener("heterion-session-expired", expire);
  });

  function unlock(event) {
    event.preventDefault();
    const value = draft.trim();
    if (!value) return;
    saveKey(value);
    key = value;
    draft = "";
  }

  function signOut() {
    saveKey("");
    key = "";
  }
</script>

{#if !key}
  <main lang="ru">
    <form class="login row-gap" onsubmit={unlock}>
      <div class="brand">Heterion Router</div>
      <h1>Подключение к шлюзу</h1>
      <p class="sub">Ключ хранится в этом браузере и подтверждает доступ к шлюзу.</p>
      <label for="operator-key">Ключ API оператора</label>
      <input id="operator-key" type="password" bind:value={draft} placeholder="sk-…" autocomplete="off" />
      <button class="primary" type="submit" disabled={!draft.trim()}>Открыть панель</button>
    </form>
  </main>
{:else}
  <div class="layout">
    <aside class="sidebar" lang="ru">
      <div class="brand">Heterion Router</div>
      <a class="skip-link" href="#router-content">К содержимому</a>
      <nav class="section-list" aria-label="Разделы панели">
        {#each NAV as [group, items] (group)}
          <div class="nav-group">
            <div class="nav-heading">{group}</div>
            {#each items as [id, label] (id)}
              <button
                class="nav"
                aria-current={tab === id ? "page" : undefined}
                onclick={() => { usageDays = 7; connectionTarget = null; tab = id; }}
              >{label}</button>
            {/each}
          </div>
        {/each}
      </nav>
      <div class="gateway-status" role="status" class:offline={health?.status === "unreachable"} class:checking={!health}>
        {#if health?.status === "unreachable"}Нет связи со шлюзом
        {:else if !health}Проверяем шлюз…
        {:else if health.status === "ok"}Шлюз доступен
        {:else if health.status}Шлюз: <bdi>{health.status}</bdi>
        {:else}Статус шлюза не получен
        {/if}
        {#if health?.backend} · <bdi>{health.backend}</bdi>{/if}
      </div>
      <button class="nav" onclick={signOut}>Выйти</button>
    </aside>
    <main class="content" id="router-content" tabindex="-1" lang="ru">
      <View {key} {connectionTarget} initialDays={usageDays} onOpenConnection={(target) => { connectionTarget = target; tab = "providers"; }} onUsage={() => { usageDays = 1; tab = "usage"; }} onModelsLimits={() => (tab = "models-limits")} />
    </main>
  </div>
{/if}
