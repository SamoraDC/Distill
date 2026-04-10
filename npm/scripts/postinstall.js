#!/usr/bin/env node
const { chmodSync, copyFileSync, existsSync, mkdirSync } = require('node:fs');
const { join, resolve } = require('node:path');

const exeName = process.platform === 'win32' ? 'distill.exe' : 'distill';
const root = resolve(__dirname, '..', '..');
const vendorDir = join(root, 'vendor', process.platform, process.arch);
const vendorBin = join(vendorDir, exeName);

const candidates = [
  process.env.DISTILL_BIN,
  join(root, 'target', 'release', exeName),
  join(root, 'target', 'debug', exeName),
].filter(Boolean);

const source = candidates.find((candidate) => existsSync(candidate));

if (source) {
  mkdirSync(vendorDir, { recursive: true });
  copyFileSync(source, vendorBin);
  if (process.platform !== 'win32') {
    chmodSync(vendorBin, 0o755);
  }
  console.log(`[distill] Linked local binary into ${vendorBin}`);
} else {
  console.log('[distill] No local compiled binary was found during postinstall.');
  console.log('[distill] The wrapper will fall back to vendor/<platform>/<arch>/, target/{release,debug}/, DISTILL_BIN, or PATH at runtime.');
  console.log('[distill] For published releases, make sure vendor/<platform>/<arch>/ contains the prebuilt distill binary.');
}
