#!/usr/bin/env node
// ROADMAP-2 goal 155: differential testing against esbuild.
//
// Each corpus package is imported by a tiny entry that records what the
// package exposes at runtime (export names, types, function arities, a
// level of nested keys, primitive values) and, when the corpus gives one,
// the result of a probe expression run against it. The entry is bundled by
// pledgepack and by esbuild (both production, NODE_ENV=production, ESM),
// each bundle runs in Node, and the two records are compared. A difference
// or a pledgepack-only failure is reported, and with --gate fails unless
// bench/differential/triage.json records a decision for that package.
//
//   node bench/differential/run.mjs --pledge-bin PATH
//        (--pnpm DIR | --node-modules DIR) [--esbuild DIR] [--corpus FILE]
//        [--only a,b] [--limit N] [--out DIR] [--gate]
//
//   --pnpm DIR          a pnpm virtual store (node_modules/.pnpm): each
//                       package is used from its own <name>@<version> dir,
//                       highest version first. Nothing is installed.
//   --node-modules DIR  a flat install (CI's weekly job: npm install of the
//                       corpus into a temp dir).
//   --esbuild DIR       esbuild's package dir (default: from the store).
//
// Packages of the corpus that are not in the store are listed as "missing";
// nothing is downloaded. Runs in Node with `window`/`self` aliased to
// globalThis, so packages that touch the DOM at import time report an error
// for both bundlers (still compared). Results: <out>/latest.md and .json.

import { spawnSync } from 'node:child_process';
import { createRequire } from 'node:module';
import { existsSync, mkdirSync, readFileSync, readdirSync, rmSync, statSync, symlinkSync, unlinkSync, writeFileSync } from 'node:fs';
import { tmpdir, cpus, totalmem, platform, arch, release } from 'node:os';
import { dirname, join, relative, resolve, basename } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const here = dirname(fileURLToPath(import.meta.url));
const argv = process.argv.slice(2);
const opt = (n, d = null) => {
  const i = argv.indexOf(n);
  return i >= 0 && argv[i + 1] !== undefined ? argv[i + 1] : d;
};
const has = (n) => argv.includes(n);

const pledgeBinArg = opt('--pledge-bin', process.env.PLEDGE_BIN);
const pledgeBin = pledgeBinArg ? resolve(pledgeBinArg) : null;
const pnpmStore = opt('--pnpm') ? resolve(opt('--pnpm')) : null;
const flatModules = opt('--node-modules') ? resolve(opt('--node-modules')) : null;
const corpusFile = resolve(opt('--corpus', join(here, 'corpus.json')));
const triageFile = resolve(opt('--triage', join(here, 'triage.json')));
const outDir = resolve(opt('--out', join(here, 'results')));
const only = opt('--only') ? new Set(opt('--only').split(',')) : null;
const limit = Number(opt('--limit', '0')) || Infinity;
const gate = has('--gate');

if (!pledgeBin || !existsSync(pledgeBin)) die('pass --pledge-bin (a release `pledge` binary)');
if (!pnpmStore && !flatModules) die('pass --pnpm <node_modules/.pnpm> or --node-modules <dir>');

function die(msg) {
  console.error(`differential: ${msg}`);
  process.exit(2);
}

// ── Locating packages ────────────────────────────────────────────────────
function cmpVersion(a, b) {
  const pa = a.split(/[.+-]/).map((x) => (/^\d+$/.test(x) ? Number(x) : x));
  const pb = b.split(/[.+-]/).map((x) => (/^\d+$/.test(x) ? Number(x) : x));
  for (let i = 0; i < Math.max(pa.length, pb.length); i++) {
    const x = pa[i] ?? 0;
    const y = pb[i] ?? 0;
    if (x === y) continue;
    if (typeof x === 'number' && typeof y === 'number') return x - y;
    return String(x) < String(y) ? -1 : 1;
  }
  return 0;
}
let storeEntries = null;
/** { modules: dir to use as the project's node_modules, pkgDir, version } */
function locate(name) {
  if (flatModules) {
    const pkgDir = join(flatModules, name);
    if (!existsSync(join(pkgDir, 'package.json'))) return null;
    return { modules: flatModules, pkgDir, version: JSON.parse(readFileSync(join(pkgDir, 'package.json'), 'utf8')).version };
  }
  storeEntries ??= readdirSync(pnpmStore);
  const prefix = `${name.replace('/', '+')}@`;
  const found = storeEntries
    .filter((e) => e.startsWith(prefix))
    .map((e) => ({ e, v: e.slice(prefix.length).split('_')[0] }))
    .filter(({ v }) => /^\d/.test(v) && !/-(alpha|beta|rc|canary|next|experimental)/.test(v))
    .sort((a, b) => cmpVersion(b.v, a.v));
  for (const { e, v } of found) {
    const modules = join(pnpmStore, e, 'node_modules');
    const pkgDir = join(modules, name);
    if (existsSync(join(pkgDir, 'package.json'))) return { modules, pkgDir, version: v };
  }
  return null;
}

function loadEsbuild() {
  let dir = opt('--esbuild');
  if (!dir) {
    const loc = locate('esbuild');
    if (!loc) die('esbuild not found in the store; pass --esbuild <dir>');
    dir = loc.pkgDir;
  }
  const req = createRequire(join(dir, 'package.json'));
  return { esbuild: req(dir), version: JSON.parse(readFileSync(join(dir, 'package.json'), 'utf8')).version };
}

// ── The entry every bundler builds ───────────────────────────────────────
function entrySource(name, probe) {
  return `import * as ns from ${JSON.stringify(name)};
function d(v, depth) {
  const t = v === null ? 'null' : typeof v;
  if (t === 'function') return depth > 0 ? { type: t, length: v.length, keys: keysOf(v, depth - 1) } : { type: t, length: v.length };
  if (t === 'object') {
    if (Array.isArray(v)) return { type: 'array', length: v.length };
    return depth > 0 ? { type: t, keys: keysOf(v, depth - 1) } : { type: t, size: Object.keys(v).length };
  }
  if (t === 'string') return { type: t, value: v.slice(0, 120) };
  if (t === 'number') return { type: t, value: Number.isFinite(v) ? v : String(v) };
  if (t === 'boolean') return { type: t, value: v };
  return { type: t };
}
function keysOf(o, depth) {
  const r = {};
  for (const k of Object.keys(o).sort()) {
    if (k === '__esModule') continue;
    try { r[k] = d(o[k], depth); } catch { r[k] = { type: 'throws' }; }
  }
  return r;
}
const named = {};
for (const k of Object.keys(ns).sort()) {
  if (k === 'default' || k === '__esModule' || k === 'module.exports') continue;
  try { named[k] = d(ns[k], 1); } catch { named[k] = { type: 'throws' }; }
}
const record = { named, default: 'default' in ns ? d(ns.default, 2) : null };
${probe ? `try { record.probe = JSON.parse(JSON.stringify((() => (${probe}))() ?? null)); } catch (e) { record.probe = { threw: String(e && e.message || e).slice(0, 200) }; }` : ''}
globalThis.__PP_DIFF__ = record;
`;
}

// Both bundles draw the same "random" numbers: redux puts some in its action
// types, which would differ on every run.
const DRIVER = (srcs) => `let seed = 1;
Math.random = () => (seed = (seed * 48271) % 2147483647) / 2147483647;
globalThis.window ??= globalThis;
globalThis.self ??= globalThis;
for (const s of ${JSON.stringify(srcs)}) await import(s);
await new Promise((r) => setTimeout(r, 20));
process.stdout.write('\\n__PP_DIFF__' + JSON.stringify(globalThis.__PP_DIFF__ ?? null) + '\\n');
`;

function walk(dir) {
  if (!existsSync(dir)) return [];
  return readdirSync(dir).flatMap((e) => {
    const p = join(dir, e);
    return statSync(p).isDirectory() ? walk(p) : [p];
  });
}

/** Run a built output dir in Node and return the recorded object. */
function execute(dir, entryFile) {
  writeFileSync(join(dir, 'package.json'), '{"type":"module"}\n');
  let srcs = [pathToFileURL(entryFile).href];
  const html = join(dir, 'index.html');
  if (existsSync(html)) {
    const tags = [...readFileSync(html, 'utf8').matchAll(/<script\b[^>]*\bsrc=["']([^"']+)["']/gi)].map((m) => m[1]);
    if (tags.length) srcs = tags;
  }
  const driver = join(dir, '__diff_driver.mjs');
  writeFileSync(driver, DRIVER(srcs));
  let loader = relative(dir, join(here, '..', 'register-root-url-loader.mjs')).split('\\').join('/');
  if (!loader.startsWith('.')) loader = `./${loader}`;
  const r = spawnSync(process.execPath, ['--import', loader, driver], {
    cwd: dir,
    encoding: 'utf8',
    timeout: 60000,
    env: { ...process.env, NODE_ENV: 'production', BENCH_OUT_DIR: dir },
  });
  const line = (r.stdout || '').split('\n').find((l) => l.startsWith('__PP_DIFF__'));
  if (r.status !== 0 || !line) {
    const lines = (r.stderr || '').split('\n');
    const err = lines.find((l) => /^\w*Error\b/.test(l.trim())) || lines.find((l) => /Error|error/.test(l)) || `exit ${r.status}`;
    return { error: err.trim().slice(0, 200) };
  }
  return { record: JSON.parse(line.slice('__PP_DIFF__'.length)) };
}

function pledgeEntry(dir) {
  const mf = join(dir, 'manifest.json');
  if (existsSync(mf)) {
    try {
      const m = JSON.parse(readFileSync(mf, 'utf8'));
      const flat = m.files ?? m.modules ?? m;
      for (const v of Object.values(flat)) {
        if (v && typeof v === 'object' && v.is_entry && v.file && existsSync(join(dir, v.file))) return join(dir, v.file);
      }
    } catch {
      /* fall through */
    }
  }
  const js = walk(dir).filter((f) => /\.m?js$/.test(f) && !f.endsWith('__diff_driver.mjs'));
  return js.find((f) => /(^|[\\/])index([.-][^\\/]*)?\.m?js$/.test(f)) ?? js[0] ?? null;
}

/** First difference between two JSON values, as a path. */
function firstDiff(a, b, path = '$') {
  if (JSON.stringify(a) === JSON.stringify(b)) return null;
  if (a && b && typeof a === 'object' && typeof b === 'object' && !Array.isArray(a) && !Array.isArray(b)) {
    const keys = [...new Set([...Object.keys(a), ...Object.keys(b)])].sort();
    for (const k of keys) {
      if (!(k in a)) return `${path}.${k}: only esbuild has it`;
      if (!(k in b)) return `${path}.${k}: only pledgepack has it`;
      const d = firstDiff(a[k], b[k], `${path}.${k}`);
      if (d) return d;
    }
  }
  return `${path}: pledgepack ${JSON.stringify(a).slice(0, 80)} vs esbuild ${JSON.stringify(b).slice(0, 80)}`;
}

// ── Main ─────────────────────────────────────────────────────────────────
const corpus = JSON.parse(readFileSync(corpusFile, 'utf8')).packages;
const triage = existsSync(triageFile) ? JSON.parse(readFileSync(triageFile, 'utf8')).packages ?? {} : {};
const { esbuild, version: esbuildVersion } = loadEsbuild();
const pledgeVersion = (spawnSync(pledgeBin, ['--version'], { encoding: 'utf8' }).stdout || '').trim();
const work = join(tmpdir(), `pp-differential-${process.pid}`);
rmSync(work, { recursive: true, force: true });
mkdirSync(work, { recursive: true });

const rows = [];
let n = 0;
for (const entry of corpus) {
  const { name, probe } = typeof entry === 'string' ? { name: entry } : entry;
  if (only && !only.has(name)) continue;
  if (n >= limit) break;
  const loc = locate(name);
  if (!loc) {
    rows.push({ name, status: 'missing' });
    continue;
  }
  n++;
  const proj = join(work, name.replace(/[@/]/g, '_'));
  mkdirSync(join(proj, 'src'), { recursive: true });
  symlinkSync(loc.modules, join(proj, 'node_modules'), platform() === 'win32' ? 'junction' : 'dir');
  writeFileSync(join(proj, 'src', 'index.js'), entrySource(name, probe));
  writeFileSync(
    join(proj, 'pledge.json'),
    JSON.stringify({
      entry: ['src/index.js'],
      outDir: 'out-pledgepack',
      mode: 'production',
      define: { 'process.env.NODE_ENV': '"production"' },
    }),
  );
  const row = { name, version: loc.version };

  const t0 = Date.now();
  const pb = spawnSync(pledgeBin, ['build', '--config', 'pledge.json'], { cwd: proj, encoding: 'utf8', timeout: 120000, env: { ...process.env, NO_COLOR: '1' } });
  row.pledgeMs = Date.now() - t0;
  let pp;
  if (pb.status !== 0) {
    const msg = `${pb.stderr || ''}\n${pb.stdout || ''}`.split('\n').map((l) => l.trim()).find((l) => /error|Error|✖/.test(l)) || `exit ${pb.status}`;
    pp = { error: `build: ${pb.error ? pb.error.message : msg.slice(0, 200)}` };
  } else {
    const ent = pledgeEntry(join(proj, 'out-pledgepack'));
    pp = ent ? execute(join(proj, 'out-pledgepack'), ent) : { error: 'no output entry' };
  }

  let es;
  try {
    await esbuild.build({
      entryPoints: [join(proj, 'src', 'index.js')],
      absWorkingDir: proj,
      bundle: true,
      format: 'esm',
      platform: 'browser',
      minify: true,
      outfile: join(proj, 'out-esbuild', 'index.js'),
      define: { 'process.env.NODE_ENV': '"production"' },
      logLevel: 'silent',
    });
    es = execute(join(proj, 'out-esbuild'), join(proj, 'out-esbuild', 'index.js'));
  } catch (e) {
    es = { error: `build: ${String(e.message).split('\n')[0].slice(0, 200)}` };
  }

  if (pp.error && es.error) {
    row.status = 'both-fail';
    row.detail = `pledgepack: ${pp.error} | esbuild: ${es.error}`;
  } else if (pp.error) {
    row.status = 'pledgepack-fails';
    row.detail = pp.error;
  } else if (es.error) {
    row.status = 'esbuild-fails';
    row.detail = es.error;
  } else {
    const diff = firstDiff(pp.record, es.record);
    row.status = diff ? 'differs' : 'same';
    if (diff) row.detail = diff;
    row.exports = Object.keys(pp.record?.named ?? {}).length + (pp.record?.default ? 1 : 0);
  }
  const t = triage[name];
  if (row.status !== 'same' && row.status !== 'both-fail') {
    row.triaged = t ? `${t.decision}: ${t.note}` : null;
  }
  // The project's node_modules is a link into the store: remove the link
  // itself before anything deletes the project dir.
  unlinkSync(join(proj, 'node_modules'));
  console.log(`${row.status.padEnd(17)} ${name}@${row.version}${row.detail ? `  ${row.detail}` : ''}`);
  rows.push(row);
}

// ── Report ───────────────────────────────────────────────────────────────
const count = (s) => rows.filter((r) => r.status === s).length;
const untriaged = rows.filter((r) => ['differs', 'pledgepack-fails'].includes(r.status) && !r.triaged);
const machine = `${platform()} ${arch()} ${release()}, ${(cpus()[0]?.model ?? '?').trim()} x${cpus().length}, ${Math.round(totalmem() / 2 ** 30)} GB, node ${process.version}`;
mkdirSync(outDir, { recursive: true });
const summary = {
  date: new Date().toISOString().slice(0, 10),
  machine,
  pledgepack: pledgeVersion,
  esbuild: esbuildVersion,
  source: pnpmStore ? 'pnpm store (packages already installed locally)' : 'flat install',
  totals: { tested: n, same: count('same'), differs: count('differs'), pledgepackFails: count('pledgepack-fails'), esbuildFails: count('esbuild-fails'), bothFail: count('both-fail'), missing: count('missing'), untriaged: untriaged.length },
  rows,
};
writeFileSync(join(outDir, 'latest.json'), JSON.stringify(summary, null, 2) + '\n');
let md = `# Differential test: pledgepack vs esbuild\n\n`;
md += `${summary.date} · ${machine}\n\n${pledgeVersion} · esbuild ${esbuildVersion} · packages from: ${summary.source}\n\n`;
md += `Tested ${n}: ${summary.totals.same} same, ${summary.totals.differs} differ, ${summary.totals.pledgepackFails} fail only with pledgepack, ${summary.totals.esbuildFails} fail only with esbuild, ${summary.totals.bothFail} fail with both. ${summary.totals.missing} corpus packages not available locally. Untriaged: ${untriaged.length}.\n\n`;
md += `| package | version | result | detail | triage |\n|---|---|---|---|---|\n`;
for (const r of rows.filter((r) => r.status !== 'missing')) {
  md += `| ${r.name} | ${r.version} | ${r.status} | ${(r.detail ?? '').replace(/\|/g, '\\|')} | ${r.triaged ?? ''} |\n`;
}
const missing = rows.filter((r) => r.status === 'missing').map((r) => r.name);
if (missing.length) md += `\nNot available locally: ${missing.join(', ')}\n`;
writeFileSync(join(outDir, 'latest.md'), md);
rmSync(work, { recursive: true, force: true });
console.log(`\ndifferential: ${JSON.stringify(summary.totals)} → ${relative(process.cwd(), join(outDir, 'latest.md'))}`);
if (gate && untriaged.length) {
  console.error(`differential: ${untriaged.length} untriaged difference(s)/failure(s): ${untriaged.map((r) => r.name).join(', ')}`);
  process.exit(1);
}
