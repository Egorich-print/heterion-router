import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';

// Contract across both request editors: Auto is available even with no saved combos.
for (const [file, send] of [['../src/views/Playground.svelte', 'model: requestedModel'], ['../../gpui/src/views/playground.rs', 'request_body(&model, &self.prompt)']]) {
  test(file + ': explicit Auto choice, direct model still sent literally', () => {
    const source = readFileSync(new URL(file, import.meta.url), 'utf8');
    assert.ok(source.includes('"heterion-router/auto"'), 'missing dynamic alias');
    assert.ok(source.includes(send));
    assert.ok(source.includes('Heterion-Auto'));
  });
}
