#!/usr/bin/env node
// ROADMAP-2 goal 181: list every file under DIR as `sha256  relative/path`,
// sorted, with forward slashes, so the same output tree gives the same list
// on Linux, macOS and Windows. CI's `cross-os-output` job writes one list
// per OS and `cross-os-output-compare` diffs them.
//
//   node scripts/hash-tree.mjs DIR [OUT]     (OUT defaults to stdout)
import { createHash } from 'node:crypto';
import { readdirSync, readFileSync, statSync, writeFileSync } from 'node:fs';
import { join, relative, sep } from 'node:path';

const [dir, out] = process.argv.slice(2);
if (!dir) {
  console.error('usage: node scripts/hash-tree.mjs DIR [OUT]');
  process.exit(2);
}
const lines = [];
(function walk(d) {
  for (const e of readdirSync(d)) {
    const p = join(d, e);
    if (statSync(p).isDirectory()) walk(p);
    else lines.push(`${createHash('sha256').update(readFileSync(p)).digest('hex')}  ${relative(dir, p).split(sep).join('/')}`);
  }
})(dir);
lines.sort((a, b) => (a.slice(66) < b.slice(66) ? -1 : a.slice(66) > b.slice(66) ? 1 : 0));
const text = lines.join('\n') + '\n';
if (out) writeFileSync(out, text);
else process.stdout.write(text);
