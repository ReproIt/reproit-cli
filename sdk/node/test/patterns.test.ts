import assert from 'node:assert/strict';
import fs from 'node:fs';
import { test } from 'node:test';
import patterns from '../src/edge/patterns.ts';
import { maskText } from '../src/edge/redact.ts';

const read = (path: string): string => fs.readFileSync(new URL(path, import.meta.url), 'utf8');
const RULES = read('../../../crates/capsule/src/redact/patterns.json');

test('the copy of the rule file is the rule file', () => {
  assert.deepEqual(patterns, JSON.parse(RULES));
  const copy = read('../src/edge/patterns.ts');
  assert.equal(copy.slice(copy.indexOf('\n') + 1), `export default ${RULES.trimEnd()};\n`);
});

test('the secrets of the shared corpus leave free text', () => {
  // The third item of a case is the result in the Cloud, which has rules of its own.
  const cases = JSON.parse(read('../../../crates/capsule/tests/secret_cases.json')) as
    [string, string, string?][];
  assert.ok(cases.length > 0);
  for (const [cut, masked] of cases) {
    // A `~` cuts each fake token, so that no whole key shape is in the file.
    const [input, want] = [cut.replaceAll('~', ''), masked.replaceAll('~', '')];
    assert.equal(maskText(input), want, cut);
  }
});
