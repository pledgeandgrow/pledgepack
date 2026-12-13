#!/usr/bin/env node
// ROADMAP-2 goal 183: `pledge verify` on a real app — PledgeStack's default
// template — built by this pledgepack binary, cold and warm.
//
//   node scripts/verify-default-template.mjs [--pledgejs DIR] [--pledge-bin PATH]
//                                            [--offline] [--keep] [--work DIR]
//
// 1. Scaffolds the default template with pledgejs's create-pledge-app
//    (`scaffold()` from its dist), points `pledgestack` at the checkout's
//    packages/cli (`link:`), and installs with pnpm.
// 2. `pledge build` with PLEDGEPACK_BINARY set to this repo's binary.
// 3. Cold: every build cache is deleted, then `pledge verify` (rebuild into
//    the out dir, `pledge verify-dist --against` byte for byte) must exit 0.
// 4. Warm: `pledge verify` again with the caches the cold run left; exit 0.
// 5. Negative control: one built chunk is changed; `pledge verify` must
//    exit 1, so a verify that compares nothing cannot pass.
//
// --offline: no network at all — the scaffolder's npm version lookup is
// stubbed (it falls back to "latest") and pnpm installs from its store only
// (`--offline`), failing instead of downloading. CI runs without it.
// Exit 0 when every step holds, 1 otherwise. Needs pledgejs built
// (`pnpm build:packages` and create-pledge-app's dist).

import { spawnSync } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, statSync, writeFileSync, appendFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const here = dirname(fileURLToPath(import.meta.url));
const repo = resolve(here, '..');
const argv = process.argv.slice(2);
const flag = (name) => argv.includes(name);
const opt = (name, fallback) => {
  const i = argv.indexOf(name);
  return i >= 0 && argv[i + 1] ? argv[i + 1] : fallback;
};

const win = process.platform === 'win32';
const pledgejs = resolve(opt('--pledgejs', process.env.PLEDGEJS_DIR || join(repo, '..', 'pledgejs')));
const defaultBin = join(repo, 'target', 'release', win ? 'pledge.exe' : 'pledge');
const pledgeBin = resolve(opt('--pledge-bin', process.env.PLEDGEPACK_BINARY || defaultBin));
const offline = flag('--offline');
const keep = flag('--keep');
const work = opt('--work', null) ? resolve(opt('--work')) : mkdtempSync(join(tmpdir(), 'pp-verify-template-'));
const cliEntry = join(pledgejs, 'packages', 'cli', 'dist', 'bin.js');
const scaffoldModule = join(pledgejs, 'packages', 'create-pledge-app', 'dist', 'index.js');
// A fixed epoch, so the cold and warm runs and the original build agree on
// every timestamp without needing a git commit in the scaffolded app.
const SOURCE_DATE_EPOCH = '1765584000';

const results = [];
function step(name, ok, detail = '') {
  results.push({ name, ok, detail });
  console.log(`${ok ? '  ✓' : '  ✖'} ${name}${detail ? ` — ${detail}` : ''}`);
}

for (const [what, p] of [['pledgejs CLI dist', cliEntry], ['create-pledge-app dist', scaffoldModule], ['pledge binary', pledgeBin]]) {
  if (!existsSync(p)) {
    console.error(`verify-default-template: ${what} not found at ${p}`);
    process.exit(1);
  }
}

function run(cmd, args, cwd, env = {}) {
  const started = Date.now();
  const r = spawnSync(cmd, args, {
    cwd,
    stdio: 'inherit',
    shell: win && !cmd.endsWith('.exe') && cmd !== process.execPath,
    env: { ...process.env, SOURCE_DATE_EPOCH, PLEDGEPACK_BINARY: pledgeBin, NO_COLOR: '1', ...env },
  });
  return { code: r.status ?? 1, ms: Date.now() - started };
}

const pledge = (args, cwd) => run(process.execPath, [cliEntry, ...args], cwd, { NODE_ENV: 'production' });

// ── 1. Scaffold ──────────────────────────────────────────────────────────
console.log(`verify-default-template: work dir ${work}`);
mkdirSync(work, { recursive: true });
const appName = 'verify-app';
const appDir = join(work, appName);
rmSync(appDir, { recursive: true, force: true });
{
  const realFetch = globalThis.fetch;
  if (offline) globalThis.fetch = async () => { throw new Error('offline'); };
  const cwd = process.cwd();
  process.chdir(work);
  try {
    const { scaffold } = await import(pathToFileURL(scaffoldModule).href);
    await scaffold({ name: appName, template: 'default', framework: 'react', installDeps: false });
  } finally {
    process.chdir(cwd);
    globalThis.fetch = realFetch;
  }
}
const pkgPath = join(appDir, 'package.json');
const pkg = JSON.parse(readFileSync(pkgPath, 'utf8'));
pkg.dependencies.pledgestack = `link:${join(pledgejs, 'packages', 'cli').replace(/\\/g, '/')}`;
// The binary under test comes from PLEDGEPACK_BINARY, not the npm package.
delete pkg.devDependencies.pledgepack;
writeFileSync(pkgPath, JSON.stringify(pkg, null, 2) + '\n');
step('scaffolded the default template', existsSync(join(appDir, 'app')));

// ── 2. Install and build ─────────────────────────────────────────────────
const install = run('pnpm', ['install', ...(offline ? ['--offline'] : []), '--ignore-scripts'], appDir);
step(`pnpm install${offline ? ' --offline' : ''}`, install.code === 0, `exit ${install.code}`);
if (install.code !== 0) finish();

const build = pledge(['build'], appDir);
step('pledge build', build.code === 0, `exit ${build.code}, ${build.ms} ms`);
if (build.code !== 0) finish();
const outDir = join(appDir, '.pledge');
step('build wrote .pledge/', existsSync(outDir));

// ── 3. Cold verify ───────────────────────────────────────────────────────
const caches = [join(appDir, 'node_modules', '.pledge-cache'), join(appDir, '.pledge-cache'), join(appDir, 'node_modules', '.cache')];
for (const c of caches) rmSync(c, { recursive: true, force: true });
const cold = pledge(['verify'], appDir);
step('pledge verify (cold: build caches deleted)', cold.code === 0, `exit ${cold.code}, ${cold.ms} ms`);
const warmCaches = caches.filter((c) => existsSync(c));
step('the cold run left a build cache for the warm run', warmCaches.length > 0, warmCaches.map((c) => c.slice(appDir.length + 1)).join(', '));

// ── 4. Warm verify ───────────────────────────────────────────────────────
const warm = pledge(['verify'], appDir);
step('pledge verify (warm: caches kept)', warm.code === 0, `exit ${warm.code}, ${warm.ms} ms`);

// ── 5. Negative control ──────────────────────────────────────────────────
function firstFile(dir, re) {
  for (const e of readdirSync(dir)) {
    const p = join(dir, e);
    if (statSync(p).isDirectory()) {
      const f = firstFile(p, re);
      if (f) return f;
    } else if (re.test(e)) return p;
  }
  return null;
}
const victim = firstFile(join(outDir, '__pledge__'), /\.m?js$/) || firstFile(outDir, /\.m?js$/);
if (!victim) {
  step('negative control: found a built chunk to change', false);
} else {
  appendFileSync(victim, '\n;globalThis.__tampered = 1;\n');
  const tampered = pledge(['verify'], appDir);
  step(`negative control: a changed ${victim.slice(appDir.length + 1)} fails verify`, tampered.code === 1, `exit ${tampered.code}`);
}
finish();

function finish() {
  const failed = results.filter((r) => !r.ok);
  const summary = results.map((r) => `- ${r.ok ? 'ok' : 'FAIL'}: ${r.name}${r.detail ? ` (${r.detail})` : ''}`).join('\n');
  if (process.env.GITHUB_STEP_SUMMARY) appendFileSync(process.env.GITHUB_STEP_SUMMARY, `### pledge verify on the default template\n${summary}\n`);
  if (!keep) rmSync(work, { recursive: true, force: true });
  console.log(failed.length ? `verify-default-template: ${failed.length} step(s) failed` : 'verify-default-template: passed');
  process.exit(failed.length ? 1 : 0);
}
