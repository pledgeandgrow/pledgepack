// Browser harness for pledgepack's Rust tests (ROADMAP-2 goals 109, 110,
// 123, 134): load a page in a real Chromium and report what happened.
//
//   node tests/browser/harness.mjs --url http://127.0.0.1:5173/ [options]
//   node tests/browser/harness.mjs --root <dir> --page index.html [options]
//
// Options:
//   --root DIR        serve DIR over HTTP on 127.0.0.1 (random port)
//   --page PATH       page under --root to open (default index.html)
//   --url URL         open URL instead (an already running server)
//   --csp VALUE       Content-Security-Policy header for --root responses
//   --until EXPR      wait until EXPR is truthy in the page (default: load)
//   --result EXPR     evaluate EXPR at the end; reported as `result`
//   --steps FILE      ES module whose default export `async (page, ctx)`
//                     runs after the page settles (ctx.until(expr), ctx.sleep)
//   --timeout MS      overall wait for --until (default 10000)
//
// Prints one JSON line: { ok, result, errors, console, violations,
// failed_requests, timed_out }. Exit code 0 when the page was driven (the
// Rust test judges the result), 2 when no browser or Playwright is
// available (the test skips), 1 on harness errors.
//
// Playwright is not a pledgepack dependency: it is loaded from
// $PLEDGE_PLAYWRIGHT or the sibling pledgejs checkout. No browser is
// downloaded: Playwright's own Chromium is tried first, then the installed
// Chrome and Edge channels.

import { createServer } from 'node:http';
import { readFile } from 'node:fs/promises';
import { existsSync } from 'node:fs';
import { join, normalize, resolve, dirname, extname, sep } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const args = {};
for (let i = 2; i < process.argv.length; i += 2) {
  args[process.argv[i].replace(/^--/, '')] = process.argv[i + 1];
}

const here = dirname(fileURLToPath(import.meta.url));
const candidates = [
  process.env.PLEDGE_PLAYWRIGHT,
  resolve(here, '../../../pledgejs/node_modules/@playwright/test/index.mjs'),
].filter(Boolean);
let chromium;
for (const c of candidates) {
  if (!existsSync(c)) continue;
  try {
    ({ chromium } = await import(pathToFileURL(c).href));
    break;
  } catch {
    /* try the next one */
  }
}
if (!chromium) {
  console.log(JSON.stringify({ ok: false, skip: 'playwright not found' }));
  process.exit(2);
}

let browser;
for (const opts of [{}, { channel: 'chrome' }, { channel: 'msedge' }]) {
  try {
    browser = await chromium.launch(opts);
    break;
  } catch {
    /* next channel */
  }
}
if (!browser) {
  console.log(JSON.stringify({ ok: false, skip: 'no Chromium, Chrome or Edge' }));
  process.exit(2);
}

const TYPES = {
  '.html': 'text/html; charset=utf-8',
  '.js': 'text/javascript; charset=utf-8',
  '.mjs': 'text/javascript; charset=utf-8',
  '.css': 'text/css; charset=utf-8',
  '.json': 'application/json',
  '.png': 'image/png',
  '.svg': 'image/svg+xml',
  '.woff2': 'font/woff2',
};

let server;
let url = args.url;
if (args.root) {
  const root = resolve(args.root);
  server = createServer(async (req, res) => {
    const path = decodeURIComponent(new URL(req.url, 'http://x').pathname);
    const file = normalize(join(root, path));
    if (!file.startsWith(root + sep) && file !== root) {
      res.writeHead(403).end();
      return;
    }
    try {
      const body = await readFile(file);
      const headers = { 'content-type': TYPES[extname(file)] || 'application/octet-stream' };
      if (args.csp) headers['content-security-policy'] = args.csp;
      res.writeHead(200, headers).end(body);
    } catch {
      res.writeHead(404).end();
    }
  });
  await new Promise((ok) => server.listen(0, '127.0.0.1', ok));
  url = `http://127.0.0.1:${server.address().port}/${args.page || 'index.html'}`;
}

const out = { ok: true, errors: [], console: [], violations: [], failed_requests: [], timed_out: false };
const page = await browser.newPage();
await page.exposeFunction('__ppViolation', (v) => out.violations.push(v));
await page.addInitScript(() => {
  document.addEventListener('securitypolicyviolation', (e) => {
    window.__ppViolation({ directive: e.violatedDirective, blocked: e.blockedURI, sample: e.sample });
  });
  window.addEventListener('unhandledrejection', (e) => {
    (window.__ppRejections = window.__ppRejections || []).push(String(e.reason && e.reason.message || e.reason));
  });
});
page.on('pageerror', (e) => out.errors.push(String(e.message || e)));
page.on('console', (m) => out.console.push(`${m.type()}: ${m.text()}`));
page.on('requestfailed', (r) => out.failed_requests.push(r.url()));
page.on('response', (r) => {
  if (r.status() >= 400) out.failed_requests.push(`${r.status()} ${r.url()}`);
});

const timeout = Number(args.timeout || 10000);
const sleep = (ms) => new Promise((ok) => setTimeout(ok, ms));
const until = async (expr, ms = timeout) => {
  const end = Date.now() + ms;
  while (Date.now() < end) {
    try {
      if (await page.evaluate(expr)) return true;
    } catch {
      /* page navigating */
    }
    await sleep(50);
  }
  out.timed_out = true;
  return false;
};

try {
  await page.goto(url, { waitUntil: 'load' });
  if (args.until) await until(args.until);
  if (args.steps) {
    const steps = (await import(pathToFileURL(resolve(args.steps)).href)).default;
    out.steps = await steps(page, { until, sleep, out });
  }
  await sleep(100);
  out.rejections = await page.evaluate(() => window.__ppRejections || []);
  if (args.result) out.result = await page.evaluate(args.result);
} catch (e) {
  out.ok = false;
  out.errors.push(`harness: ${e && e.message}`);
}
await browser.close();
if (server) server.close();
console.log(JSON.stringify(out));
process.exit(0);
