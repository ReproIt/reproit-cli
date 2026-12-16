import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';

export const root = path.resolve(import.meta.dirname, '..');
export const repo = path.resolve(root, '../..');
export const bin = process.env['REPROIT_BIN'] ?? path.join(repo, 'target/debug/reproit');

// The project dir gets its own node_modules: links to ours, plus the built package itself.
export function makeProject(dir: string): void {
  const mods = path.join(dir, 'node_modules');
  fs.mkdirSync(path.join(mods, '@reproit'), { recursive: true });
  for (const name of fs.readdirSync(path.join(root, 'node_modules'))) {
    const from = path.join(root, 'node_modules', name);
    if (!name.startsWith('.')) fs.symlinkSync(from, path.join(mods, name));
  }
  fs.symlinkSync(root, path.join(mods, '@reproit/node'));
}

export function buildPackage(): void {
  const build = spawnSync('npx', ['tsc', '-p', 'tsconfig.build.json'], { cwd: root, encoding: 'utf8' });
  assert.equal(build.status, 0, build.stdout + build.stderr);
}
