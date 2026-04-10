#!/usr/bin/env node
const { spawnSync } = require('node:child_process');
const { existsSync } = require('node:fs');
const { join, resolve } = require('node:path');

const args = process.argv.slice(2);
const exeName = process.platform === 'win32' ? 'distill.exe' : 'distill';
const root = resolve(__dirname, '..', '..');
const candidates = [
  process.env.DISTILL_BIN,
  join(root, 'target', 'release', exeName),
  join(root, 'target', 'debug', exeName),
  join(root, 'vendor', process.platform, process.arch, exeName),
].filter(Boolean);

const candidate = candidates.find((item) => existsSync(item)) || 'distill';
const result = spawnSync(candidate, args, {
  stdio: 'inherit',
  shell: process.platform === 'win32' && candidate === 'distill',
});

if (result.error) {
  console.error('[distill] Failed to launch binary.');
  console.error('[distill] Looked for binaries in:');
  for (const path of candidates) {
    console.error(`  - ${path}`);
  }
  console.error('[distill] You can either:');
  console.error('  1. Build locally with `cargo build` and run the wrapper again,');
  console.error('  2. Set `DISTILL_BIN=/absolute/path/to/distill`, or');
  console.error('  3. Install the Rust binary with `cargo install distill`.');
  process.exit(1);
}

process.exit(result.status ?? 0);
