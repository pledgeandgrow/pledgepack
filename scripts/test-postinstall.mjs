// Runs the real bin/postinstall.js in a folder of its own, against scripted
// server answers (no network): what it retries, and what it says when it stops.
// Usage: node --test scripts/test-postinstall.mjs
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { after, test } from 'node:test';
import { fileURLToPath, pathToFileURL } from 'node:url';

const root = join(dirname(fileURLToPath(import.meta.url)), '..');
const win = process.platform === 'win32';
const binary = win ? 'pledge.exe' : 'pledge';
const platformKey = `${process.platform}-${process.arch}`;
// System folders only: a cosign on PATH would check the made-up archive.
const systemPath = win ? join(process.env.SystemRoot, 'System32') : '/usr/bin:/bin';

const work = mkdtempSync(join(tmpdir(), 'pledge-postinstall-'));
after(() => rmSync(work, { recursive: true, force: true }));

writeFileSync(join(work, binary), 'the binary');
const archive = join(work, win ? 'a.zip' : 'a.tar.gz');
const packed = spawnSync(win ? join(systemPath, 'tar.exe') : 'tar', [win ? '-acf' : '-czf', archive, '-C', work, binary]);
assert.equal(packed.status, 0, String(packed.stderr));
const sha256 = createHash('sha256').update(readFileSync(archive)).digest('hex');

// Stands in for fetch. Each file has a list of answers: a status, or the code
// of a broken connection; the last one repeats. Waits are cut to nothing.
const preload = join(work, 'preload.mjs');
writeFileSync(preload, `
import { appendFileSync, readFileSync } from 'node:fs';
const { answers, archive, sha256, log } = JSON.parse(process.env.TEST_SERVER);
const wait = globalThis.setTimeout;
globalThis.setTimeout = (run, ms, ...rest) => { appendFileSync(log, 'wait ' + ms + '\\n'); return wait(run, 0, ...rest); };
globalThis.fetch = async (url) => {
  const kind = url.endsWith('.sha256') ? 'checksum' : url.endsWith('.sigstore.json') ? 'bundle' : 'archive';
  appendFileSync(log, kind + '\\n');
  const list = answers[kind] ?? [200];
  const answer = list.length > 1 ? list.shift() : list[0];
  if (answer === 'TimeoutError') throw new DOMException('timed out', answer);
  if (typeof answer === 'string') throw new TypeError('fetch failed', { cause: Object.assign(new Error(answer), { code: answer }) });
  return new Response(answer === 200 ? { archive: readFileSync(archive), checksum: sha256, bundle: '{}' }[kind] : 'no', { status: answer });
};
`);

let n = 0;
function install(answers, checksum = sha256) {
  const app = join(work, `app-${++n}`);
  mkdirSync(join(app, 'bin'), { recursive: true });
  for (const f of ['bin/postinstall.js', 'package.json', 'platforms.json']) copyFileSync(join(root, f), join(app, f));
  const log = join(app, 'log.txt');
  writeFileSync(log, '');
  const clean = Object.fromEntries(Object.entries(process.env).filter(([k]) => !/^(path$|pledge_|npm_config_|https?_proxy$)/i.test(k)));
  const r = spawnSync(process.execPath, ['--import', pathToFileURL(preload).href, join(app, 'bin', 'postinstall.js')], {
    encoding: 'utf8',
    env: { ...clean, PATH: systemPath, PLEDGE_DOWNLOAD_BASE: 'https://mirror.invalid', TEST_SERVER: JSON.stringify({ answers, archive, sha256: checksum, log }) },
  });
  const lines = readFileSync(log, 'utf8').trim().split('\n');
  return {
    status: r.status, output: r.stdout + r.stderr,
    installed: existsSync(join(app, 'bin', platformKey, binary)),
    asked: (kind) => lines.filter((l) => l === kind).length,
    waits: lines.filter((l) => l.startsWith('wait')).map((l) => Number(l.slice(5))),
  };
}

test('installs at the first try, without waiting', () => {
  const r = install({});
  assert.equal(r.status, 0, r.output);
  assert.ok(r.installed, r.output);
  assert.deepEqual(r.waits, []);
});

for (const kind of ['archive', 'checksum', 'bundle']) {
  test(`${kind}: gets over busy servers and a broken connection`, () => {
    const r = install({ [kind]: [504, 429, 'ECONNRESET', 200] });
    assert.equal(r.status, 0, r.output);
    assert.ok(r.installed, r.output);
    assert.equal(r.asked(kind), 4);
    assert.deepEqual(r.waits, [1000, 3000, 8000]);
  });
}

for (const kind of ['checksum', 'bundle']) {
  test(`${kind}: a server that stays down fails the install, and names no switch that turns a check off`, () => {
    const r = install({ [kind]: [504] });
    assert.equal(r.status, 1, r.output);
    assert.ok(!r.installed);
    assert.equal(r.asked(kind), 4);
    assert.match(r.output, /run the install again/);
    assert.doesNotMatch(r.output, /PLEDGE_SKIP_CHECKSUM|PLEDGE_ALLOW_UNSIGNED/);
  });
}

test('a file that is not there is final', () => {
  const r = install({ checksum: [404] });
  assert.equal(r.status, 1, r.output);
  assert.ok(!r.installed);
  assert.equal(r.asked('checksum'), 1);
  assert.match(r.output, /refusing to install unverified/);
});

test('a wrong checksum is final', () => {
  const r = install({}, '0'.repeat(64));
  assert.equal(r.status, 1, r.output);
  assert.ok(!r.installed);
  assert.equal(r.asked('archive'), 1);
  assert.match(r.output, /Checksum mismatch/);
});

for (const code of ['ENOTFOUND', 'TimeoutError']) {
  test(`${code}: does not keep an install waiting`, () => {
    const r = install({ archive: [code] });
    assert.equal(r.asked('archive'), 1);
    assert.deepEqual(r.waits, []);
    assert.ok(!r.installed);
  });
}
