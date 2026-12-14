import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";

const root = fileURLToPath(new URL("../../../", import.meta.url));
const read = (path) => readFileSync(root + path, "utf8");
const stripComments = (text) => text.replace(/<!--[\s\S]*?-->/g, "").replace(/\/\*[\s\S]*?\*\//g, "");

test("ModelsLimits: Escape closes details from every interactive child", () => {
  const source = stripComments(read("desktop/ui/src/views/ModelsLimits.svelte"));
  assert.match(source, /<tr data-row-key=\{row.key\} class="detail"[^>]*onkeydown=\{closeDetails\}/);
  assert.match(source, /onkeydown=\{closeDetails\} onclick=\{\(\) => onOpenConnection/);
  assert.match(source, /function closeDetails\(event\)/);
});

test("ModelsLimits: local keyboard focus keeps the global high-contrast gap", () => {
  const source = read("desktop/ui/src/views/ModelsLimits.svelte");
  assert.match(source, /:focus-visible \{[^}]*box-shadow:\s*0 0 0 2px var\(--bg\)/s);
});

test("Providers: unavailable buttons use native disabled semantics", () => {
  const source = stripComments(read("desktop/ui/src/views/Providers.svelte"));
  assert.doesNotMatch(source, /aria-disabled=/);
  assert.match(source, /<button disabled=\{Boolean\(snapshots.connections.loading\)\} onclick=\{load\}>/);
  assert.match(source, /<button disabled=\{Boolean\(snapshots.accounts.loading\)\} onclick=\{loadQuota\}>/);
  assert.match(source, /disabled=\{savingId !== null\}/);
  assert.match(source, /disabled=\{probingId !== null \|\| Boolean\(snapshots.matrix.loading\)\}/);
});

test("Providers: disabled controls are visibly and non-interactively disabled", () => {
  const css = read("desktop/ui/src/app.css");
  assert.match(css, /button:disabled[^{]*\{[^}]*cursor:\s*default/s);
  assert.match(css, /button:disabled[^{]*\{[^}]*color:\s*var\(--muted\)/s);
});

test("reduced motion disables smooth scrolling and motion effects", () => {
  const css = read("desktop/ui/src/app.css");
  const reduce = css.match(/@media \(prefers-reduced-motion:\s*reduce\)\s*\{([\s\S]*?)\n\}/)?.[1] ?? "";
  assert.ok(reduce, "нужна ветка prefers-reduced-motion: reduce");
  assert.match(reduce, /scroll-behavior:\s*auto\s*!important/);
  assert.match(reduce, /animation-duration:\s*0\.01ms\s*!important/);
  assert.match(reduce, /transition-duration:\s*0\.01ms\s*!important/);
});

test("150% text zoom: ModelsLimits and Providers preserve shrinkable, wrapping layouts", () => {
  const models = stripComments(read("desktop/ui/src/views/ModelsLimits.svelte"));
  const providers = stripComments(read("desktop/ui/src/views/Providers.svelte"));
  assert.match(models, /\.screen \{[^}]*min-width:\s*0/s);
  assert.match(models, /th, td \{[^}]*overflow-wrap:\s*anywhere/s);
  assert.match(providers, /\.rows \{[^}]*max-block-size:\s*22rem[^}]*overflow-y:\s*auto/s);
  assert.match(providers, /overflow-wrap:\s*anywhere/);
  assert.match(providers, /@media \(max-width:\s*46em\)/);
});

test("ARIA and pagination: explicit table headings and existing page contract stay intact", () => {
  const source = stripComments(read("desktop/ui/src/views/ModelsLimits.svelte"));
  assert.match(source, /<th scope="col">/);
  assert.match(source, /<th scope="row">/);
  assert.match(source, /const start = \$derived\(position.start\)/);
  assert.match(source, /const end = \$derived\(Math.min\(start \+ PAGE_SIZE, current.length\)\)/);
  assert.match(source, /const page = \$derived\(current.slice\(start, end\)\)/);
});
