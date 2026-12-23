// Browser smoke for the bundle served by `thegn serve` (tasks 7.1/7.3).
// Run with: node gui/web/tests/serve-smoke.mjs URL [EVIDENCE_DIR]
// URL is `https://<server>/` or the `/pair` link the server prints; the page
// must boot the wasm client (a canvas appears, the status line never errors).
// Attach/type/drop/reconnect needs a live daemon and is not covered here.
import assert from 'node:assert/strict';
import { mkdirSync } from 'node:fs';
import { join } from 'node:path';
import { chromium } from 'playwright';

const url = process.argv[2];
assert.ok(url, 'usage: serve-smoke.mjs URL [EVIDENCE_DIR]');
const evidenceDir = process.argv[3] ?? '/tmp/the-3984';
mkdirSync(evidenceDir, { recursive: true });
const browser = await chromium.launch();
const page = await browser.newPage();
const errors = [];
page.on('pageerror', e => errors.push(String(e)));

try {
  const response = await page.goto(url);
  assert.ok(response && response.ok(), `GET ${url} answered ${response && response.status()}`);
  assert.equal(await page.title(), 'thegn');
  await page.locator('canvas').first().waitFor({ state: 'attached', timeout: 60_000 });
  const status = page.locator('#status.error');
  assert.equal(await status.count(), 0, `client reported: ${await status.allTextContents()}`);
  assert.deepEqual(errors, []);
  await page.screenshot({ path: join(evidenceDir, 'serve-smoke.png') });
  console.log('serve-smoke: ok');
} finally {
  await browser.close();
}
