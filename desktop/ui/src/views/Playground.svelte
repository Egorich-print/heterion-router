<script>
  import { getJson, postJson } from "../api.js";

  let { key } = $props();
  let models = $state([]);
  let model = $state("");
  let prompt = $state("Reply with exactly: PONG");
  let reply = $state("");
  let meta = $state("");
  let busy = $state(false);
  let error = $state("");
  let ok = $state(false);
  let recent = $state([]);

  $effect(() => {
    if (!key) return;
    let cancelled = false;
    getJson("/api/combos", key)
      .then((payload) => {
        if (cancelled) return;
        const combos = payload.combos.map((combo) => combo.name);
        models = combos;
        if (!model && combos.length) model = combos[0];
      })
      .catch((err) => {
        if (!cancelled) error = err.message;
      });
    return () => {
      cancelled = true;
    };
  });

  async function send(event) {
    event.preventDefault();
    if (busy) return;
    busy = true;
    reply = "";
    meta = "";
    error = "";
    ok = false;
    const started = performance.now();
    const requestedModel = model.trim();
    try {
      const payload = await postJson("/v1/chat/completions", key, {
        model: requestedModel,
        messages: [{ role: "user", content: prompt }],
        max_tokens: 512,
      });
      const choice = payload.choices?.[0];
      reply = choice?.message?.content ?? JSON.stringify(choice ?? payload, null, 2);
      meta = `${payload.model ?? requestedModel} · ${choice?.finish_reason ?? "?"} · ${Math.round(
        performance.now() - started,
      )} мс · ${payload.usage?.total_tokens ?? 0} токенов`;
      ok = true;
      recent = [requestedModel, ...recent.filter((item) => item !== requestedModel)].slice(0, 5);
    } catch (err) {
      // The draft stays in place so the operator can correct the request.
      error = err.message;
    } finally {
      busy = false;
    }
  }
</script>

<svelte:head><title>Проверка запроса · Heterion Router</title></svelte:head>
<h1>Проверка запроса</h1>
<p class="sub">Реальный запрос через шлюз — так же, как его отправил бы клиент.</p>
<p class="notice warn" role="note">Запрос реальный: он идёт через шлюз и может расходовать квоту подключения.</p>

{#if error}<div class="error" role="alert">{error}</div>{/if}

<form class="playground" onsubmit={send}>
  <div class="toolbar top-row">
    <label class="model-field">
      Модель
      <input bind:value={model} list="known-models" placeholder="комбо или provider/model" aria-label="Модель" />
    </label>
    <datalist id="known-models">
      {#each models as name}<option value={name}></option>{/each}
    </datalist>
    <button type="button" disabled={busy} onclick={() => { model = "heterion-router/auto"; }}>Heterion-Auto</button>
    <button class="primary" type="submit" disabled={busy || !model.trim()}>
      {busy ? "Отправляем…" : "Отправить"}
    </button>
  </div>
  {#if recent.length}
    <div class="recent" role="group" aria-label="Последние выборы">
      <span class="muted">Недавние:</span>
      {#each recent as name}<button type="button" class="choice" onclick={() => { model = name; }}>{name}</button>{/each}
    </div>
  {/if}
  <div class="work">
    <section class="editor" aria-labelledby="request-heading">
      <h2 id="request-heading">Запрос</h2>
      <textarea bind:value={prompt} aria-label="Текст запроса" placeholder="Текст запроса…"></textarea>
    </section>
    <section class="result" aria-labelledby="result-heading" aria-live="polite">
      <h2 id="result-heading">Результат</h2>
      {#if meta}
        <p class="meta">{#if ok}<span class="signal-mark">Успешно</span> · {/if}{meta}</p>
        <pre class="reply">{reply}</pre>
      {:else}
        <p class="muted placeholder">{busy ? "Отправляем запрос…" : "Отправьте запрос — ответ появится здесь."}</p>
      {/if}
    </section>
  </div>
</form>
<style>
  .notice.warn{border-inline-start-color:var(--limit)}
  .playground{display:flex;flex-direction:column;gap:12px}
  .top-row{margin-bottom:0}
  .model-field{display:flex;align-items:center;gap:8px;color:var(--muted);font-size:.75rem;line-height:1rem}
  .model-field input{min-width:16rem}
  .recent{display:flex;flex-wrap:wrap;align-items:center;gap:.5rem}
  .choice{border:1px solid transparent;background:transparent;color:var(--muted);min-height:var(--row-height);padding:.25rem .5rem;border-radius:var(--radius);cursor:pointer;font:inherit}
  .choice:hover{color:var(--paper);background:var(--raised)}
  .work{display:grid;grid-template-columns:minmax(0,1fr);gap:16px;align-items:start}
  .editor,.result{min-width:0;display:flex;flex-direction:column;gap:8px}
  .editor h2,.result h2{margin:0;font-size:1rem}
  .editor textarea{min-height:220px}
  .result .reply{min-height:120px;max-height:60vh;overflow:auto}
  .meta{margin:0;color:var(--muted);font-size:.75rem;line-height:1rem;font-variant-numeric:tabular-nums}
  .signal-mark{color:var(--signal);font-weight:600}
  .placeholder{margin:0;padding:12px;border:1px solid var(--rule);border-radius:var(--radius);background:var(--raised);min-height:120px}
  @media(min-width:75rem){.work{grid-template-columns:minmax(0,1fr) minmax(0,1fr)}}
</style>
