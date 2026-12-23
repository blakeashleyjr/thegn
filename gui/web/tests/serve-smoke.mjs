// Browser acceptance for the client bundle served by `thegn serve` (tasks 7.1/7.3).
// Run by test/web-client-smoke.sh, which starts a disposable daemon with one
// attachable session and mints the pairing link:
//
//   PAIR_URL=<link from `thegn pair new`> TYPED_FILE=<file the session appends to> \
//     node gui/web/tests/serve-smoke.mjs [EVIDENCE_DIR]
//
// PAIR_URL's host:port is the daemon's; the page is loaded through a local
// forwarding proxy (same origin for page and API) so the test can cut every
// connection and watch the client reconnect. The pairing code and the token are
// credentials: nothing below prints a URL, header or frame.
import assert from 'node:assert/strict';
import { randomUUID } from 'node:crypto';
import { existsSync, mkdirSync, readFileSync } from 'node:fs';
import http from 'node:http';
import net from 'node:net';
import { join } from 'node:path';
import { chromium } from 'playwright';

const pairUrl = process.env.PAIR_URL;
const typedFile = process.env.TYPED_FILE;
assert.ok(pairUrl && typedFile, 'PAIR_URL and TYPED_FILE are required');
const evidenceDir = process.argv[2] ?? '/tmp/the-3984';
mkdirSync(evidenceDir, { recursive: true });
const target = new URL(pairUrl);
assert.equal(target.pathname, '/pair', 'the advertised link must be the /pair page');

// Forward HTTP and WebSocket upgrades to the daemon; `cut()` kills every open
// connection (the daemon keeps running, so the client can reconnect).
function startProxy(port) {
  const sockets = new Set();
  const track = s => {
    sockets.add(s);
    s.on('close', () => sockets.delete(s));
    s.on('error', () => s.destroy());
  };
  const server = http.createServer((req, res) => {
    const up = http.request(
      { host: target.hostname, port, method: req.method, path: req.url, headers: req.headers },
      r => {
        res.writeHead(r.statusCode, r.headers);
        r.pipe(res);
      },
    );
    up.on('socket', track);
    up.on('error', () => res.destroy());
    req.pipe(up);
  });
  server.on('connection', track);
  server.on('upgrade', (req, sock, head) => {
    const up = net.connect(port, target.hostname, () => {
      const lines = Object.entries(req.headers).map(([k, v]) => `${k}: ${v}`);
      up.write(`${req.method} ${req.url} HTTP/1.1\r\n${lines.join('\r\n')}\r\n\r\n`);
      up.write(head);
      sock.pipe(up);
      up.pipe(sock);
    });
    track(up);
    up.on('error', () => sock.destroy());
  });
  return new Promise(resolve =>
    server.listen(0, '127.0.0.1', () =>
      resolve({
        origin: `http://127.0.0.1:${server.address().port}`,
        cut: () => [...sockets].forEach(s => s.destroy()),
        close: () => server.close(),
      })),
  );
}

const sleep = ms => new Promise(r => setTimeout(r, ms));
async function until(what, cond, timeoutMs = 60_000) {
  const end = Date.now() + timeoutMs;
  while (Date.now() < end) {
    if (await cond()) return;
    await sleep(200);
  }
  assert.fail(`timed out waiting for ${what}`);
}
const typed = () => (existsSync(typedFile) ? readFileSync(typedFile, 'utf8') : '');

const proxy = await startProxy(Number(target.port));
const browser = await chromium.launch({
  args: ['--use-angle=swiftshader', '--enable-unsafe-swiftshader', '--enable-unsafe-webgpu',
    '--ignore-gpu-blocklist'],
});
const page = await browser.newPage();
const errors = [];
const seen = []; // { path, status, bearer } for control-API responses
const sockets = []; // { attach, frames, closed }
page.on('pageerror', e => errors.push(String(e)));
page.on('response', async r => {
  const u = new URL(r.url());
  if (!u.pathname.startsWith('/v1/')) return;
  const auth = (await r.request().allHeaders())['authorization'] ?? '';
  seen.push({ path: u.pathname, status: r.status(), bearer: auth.startsWith('Bearer tgc1_') });
});
page.on('websocket', ws => {
  const entry = { attach: new URL(ws.url()).pathname.endsWith('/attach'), frames: 0, closed: false };
  ws.on('framereceived', () => { entry.frames += 1; });
  ws.on('close', () => { entry.closed = true; });
  sockets.push(entry);
});
const attached = () => sockets.filter(s => s.attach);

try {
  // The advertised link: the same-origin /pair page forwards into the client.
  await page.goto(`${proxy.origin}/pair${target.hash}`);
  await until('the pair page to forward into the client', () => new URL(page.url()).pathname === '/');
  // The client redeemed the single-use code and removed it from the address bar.
  await until('the pairing code to leave the address bar', () => !page.url().includes('tgp1_'));
  await until('a successful pairing', () => seen.some(r => r.path === '/v1/pair' && r.status === 200));

  // Real readiness: GPU setup finished (status hidden) and did not fail.
  await page.locator('canvas').first().waitFor({ state: 'attached', timeout: 60_000 });
  await page.locator('#status.hidden').waitFor({ state: 'attached', timeout: 60_000 });
  assert.equal(await page.locator('#status.error').count(), 0, 'client reported an error');

  // Authenticated session data, then an attach with streamed frames.
  assert.ok(seen.some(r => r.path === '/v1/sessions' && r.status === 200 && r.bearer),
    'no authenticated /v1/sessions response');
  await until('an attach websocket with frames', () => attached().some(s => s.frames > 0));

  // Typed input reaches the session.
  const canvas = page.locator('canvas').first();
  await canvas.click();
  const first = `smoke-${randomUUID()}`;
  await page.keyboard.type(`${first}\n`);
  await until('typed input in the session', () => typed().includes(first), 30_000);
  await page.screenshot({ path: join(evidenceDir, 'serve-smoke-attached.png') });

  // Connection loss, reconnect and a fresh stream of frames.
  const before = attached().length;
  proxy.cut();
  await until('the attach socket to close', () => attached().some(s => s.closed), 30_000);
  await until('a new attach websocket delivering frames',
    () => attached().length > before && attached().slice(before).some(s => s.frames > 0), 90_000);

  // The reconnected client still drives the session.
  await canvas.click();
  const second = `smoke-${randomUUID()}`;
  await page.keyboard.type(`${second}\n`);
  await until('typed input after reconnect', () => typed().includes(second), 30_000);
  assert.deepEqual(errors, []);
  await page.screenshot({ path: join(evidenceDir, 'serve-smoke-reconnected.png') });
  console.log('serve-smoke: ok');
} catch (e) {
  // Playwright errors can quote the navigated URL, which carries the code.
  console.error(`serve-smoke: FAILED: ${String(e && e.message || e).replace(/tg[cpw]1_[0-9a-f_]+/g, 'tg…')}`);
  process.exitCode = 1;
} finally {
  await browser.close();
  proxy.close();
}
