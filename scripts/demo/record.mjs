// Purpose: Record the README video (demo.mp4, demo.gif) and its pictures from a Zenith with sample data.
// Caller: .github/workflows/demo.yml. Usage: record.mjs <url> <directory>
// Dependencies: playwright, ffmpeg, scripts/demo/seed.py run before.
// Side effects: Writes into the directory. Clicks through the pages, saves nothing in Zenith but the theme.
import { execFileSync } from 'node:child_process';
import { mkdirSync, rmSync, writeFileSync } from 'node:fs';
import { chromium } from 'playwright';

const [base, out] = process.argv.slice(2);
const browser = await chromium.launch({ channel: 'chrome' });
const theme = (name) => fetch(`${base}/api/user/preferences`, {
  method: 'PUT',
  headers: { 'content-type': 'application/json', origin: base },
  body: JSON.stringify({ theme: name, timezone: 'browser' }),
}).then((reply) => { if (!reply.ok) throw new Error(`theme ${name}: ${reply.status}`); });
const settled = async (page) => {
  await page.waitForLoadState('networkidle', { timeout: 15000 }).catch(() => {});
  await page.locator('.orbit-loader').waitFor({ state: 'detached', timeout: 15000 }).catch(() => {});
  await page.waitForTimeout(1500);
};
const failures = [];

const explore = (query) => `/explore?left=${encodeURIComponent(JSON.stringify({
  datasource: 'demo', queries: [{ refId: 'A', datasource: { type: 'testdata', uid: 'demo' }, ...query }],
  range: { from: 'now-1h', to: 'now' },
}))}`;

// Pictures.
mkdirSync(`${out}/pictures`, { recursive: true });
const pictures = [
  ['dashboard', '/d/demo-shop', 'dark'], ['hosts', '/d/demo-hosts', 'dark'], ['logs-and-traces', '/d/demo-logs', 'dark'],
  ['map', '/d/demo-map', 'dark'], ['panel-editor', '/d/demo-shop?editPanel=5', 'dark'],
  ['explore', explore({ scenarioId: 'logs', lines: 40, labels: 'service=shop' }), 'dark'],
  ['alert-rules', '/alerting/list', 'dark'], ['contact-points', '/alerting/notifications', 'dark'],
  ['folders', '/dashboards', 'dark'], ['dashboard-light', '/d/demo-shop', 'light'],
];
let shown = '';
for (const [name, path, wanted] of pictures) {
  if (wanted !== shown) await theme((shown = wanted));
  const page = await browser.newPage({ viewport: { width: 1440, height: 900 }, deviceScaleFactor: 2, colorScheme: wanted, timezoneId: 'Asia/Jakarta' });
  page.on('console', (message) => message.type() === 'error' && console.log(`${name}: ${message.text().slice(0, 300)}`));
  page.on('pageerror', (error) => failures.push(`${name}: ${error.message}`));
  page.on('response', (reply) => reply.status() >= 400 && console.log(`${name}: ${reply.status()} ${reply.request().method()} ${reply.url()}`));
  await page.goto(base + path);
  await settled(page);
  await page.screenshot({ path: `${out}/pictures/${name}.png` });
  await page.close();
}

// Video.
await theme('dark');
const frames = `${out}/frames`;
mkdirSync(frames, { recursive: true });
const context = await browser.newContext({ viewport: { width: 1280, height: 800 }, colorScheme: 'dark', timezoneId: 'Asia/Jakarta' });
const page = await context.newPage();
// A headless page shows no pointer, so one is drawn where the mouse is.
await page.addInitScript(() => addEventListener('DOMContentLoaded', () => {
  const dot = document.createElement('div');
  Object.assign(dot.style, { position: 'fixed', zIndex: 2147483647, width: '18px', height: '18px', margin: '-9px', borderRadius: '50%',
    background: 'rgb(245 239 228 / 0.35)', border: '2px solid rgb(199 123 179)', pointerEvents: 'none',
    left: `${sessionStorage.x || 640}px`, top: `${sessionStorage.y || 400}px` });
  document.documentElement.append(dot);
  addEventListener('mousemove', (event) => {
    sessionStorage.x = event.clientX; sessionStorage.y = event.clientY;
    dot.style.left = `${event.clientX}px`; dot.style.top = `${event.clientY}px`;
  }, true);
}));
const shots = [];
// Since when the page loads. Of a long wait only the start is kept.
let waiting = 0;
const until = async (shown) => { waiting = Date.now(); try { await shown.first().waitFor({ timeout: 30000 }); } finally { waiting = 0; } };
const cdp = await context.newCDPSession(page);
cdp.on('Page.screencastFrame', async ({ data, metadata, sessionId }) => {
  if (!waiting || Date.now() - waiting < 600) shots.push([metadata.timestamp, data]);
  await cdp.send('Page.screencastFrameAck', { sessionId }).catch(() => {});
});
const wait = (time) => page.waitForTimeout(time);
// Moves inside the running app, as a click on a link does, so that no blank page is recorded.
const go = async (path, shown) => {
  await page.evaluate((to) => { history.pushState({}, '', to); dispatchEvent(new PopStateEvent('popstate', { state: {} })); }, path);
  await until(shown);
  await wait(1500);
};
const move = async (target) => {
  const box = await target.first().boundingBox({ timeout: 8000 });
  await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2, { steps: 25 });
  await wait(250);
};
const click = async (target) => { await move(target); await page.mouse.down(); await page.mouse.up(); await wait(1200); };
const scroll = async (by) => { for (let i = 0; i < 24; i++) { await page.mouse.wheel(0, by / 24); await wait(25); } await wait(700); };
// One step that fails is reported at the end, the others are still recorded.
const chapter = async (name, steps) => { try { await steps(); } catch (error) { failures.push(`${name}: ${error.message.split('\n')[0]}`); } };

// Every page is opened once before, so that the video does not wait for scripts the browser has not read yet.
const logs = explore({ scenarioId: 'logs', lines: 40, labels: 'service=shop' });
for (const path of ['/d/demo-shop?editPanel=5', '/d/demo-hosts', logs, '/alerting/list', '/alerting/notifications', '/d/demo-map', '/d/demo-shop']) {
  await page.goto(base + path);
  await settled(page);
  const slow = await page.evaluate(() => performance.getEntriesByType('resource').filter((one) => one.duration > 1000).map((one) => `${Math.round(one.duration)} ms ${one.name}`));
  if (slow.length) console.log(`slow on ${path.slice(0, 40)}:\n  ${slow.join('\n  ')}`);
}
await cdp.send('Page.startScreencast', { format: 'jpeg', quality: 92, everyNthFrame: 1 });
await chapter('dashboard', async () => {
  await wait(1000);
  await move(page.locator('.uplot').first());
  await scroll(500);
  await scroll(-500);
  await click(page.getByTestId('data-testid TimePicker Open Button'));
  await click(page.getByText('Last 24 hours', { exact: true }));
  await wait(1200);
});
await chapter('panel editor', async () => {
  await move(page.getByText('Requests per second in Jakarta'));
  await page.keyboard.press('e');
  const picker = page.getByTestId('data-testid toggle-viz-picker');
  const pressed = Date.now();
  await until(picker);
  console.log(`panel editor open after ${Date.now() - pressed} ms`);
  await wait(1500);
  await click(picker);
  await wait(1200);
  await page.keyboard.press('Escape');
});
// A full load leaves the editor without the question about unsaved changes.
page.on('dialog', (dialog) => dialog.accept());
await chapter('hosts', async () => { await page.goto(`${base}/d/demo-hosts`); await until(page.locator('.uplot')); await wait(1500); await scroll(700); });
await chapter('explore', async () => { await go(logs, page.getByText('Logs volume')); await scroll(400); await wait(800); });
await chapter('alerting', async () => { await go('/alerting/list', page.getByText('Zenith-managed')); await wait(800); await go('/alerting/notifications', page.getByText('Shop on call')); await wait(500); });
await chapter('map', async () => { await go('/d/demo-map', page.locator('.ol-viewport canvas')); await wait(2500); });
await chapter('light', async () => { await theme('light'); await page.goto(`${base}/d/demo-shop`); await until(page.locator('.uplot')); await wait(1000);
  // A page that stands still sends no frame.
  await move(page.locator('.uplot')); await scroll(500); await scroll(-500); await wait(800); });
await cdp.send('Page.stopScreencast');
await browser.close();

shots.sort((a, b) => a[0] - b[0]);
writeFileSync(`${frames}/list.txt`, shots.map(([at, data], i) => {
  const name = `${String(i).padStart(5, '0')}.jpg`;
  writeFileSync(`${frames}/${name}`, Buffer.from(data, 'base64'));
  // A page that loads for long is cut short.
  return `file '${name}'\nduration ${Math.min((shots[i + 1]?.[0] ?? at + 1) - at, 1.5).toFixed(4)}\n`;
}).join(''));
const ffmpeg = (...args) => execFileSync('ffmpeg', ['-y', '-loglevel', 'error', ...args], { stdio: 'inherit' });
ffmpeg('-f', 'concat', '-safe', '0', '-i', `${frames}/list.txt`, '-vf', 'fps=30,format=yuv420p', '-c:v', 'libx264', '-crf', '20', '-movflags', '+faststart', `${out}/zenith-demo.mp4`);
ffmpeg('-i', `${out}/zenith-demo.mp4`, '-vf', 'fps=8,scale=900:-1:flags=lanczos,split[a][b];[a]palettegen=max_colors=128[p];[b][p]paletteuse=dither=bayer:bayer_scale=4', `${out}/zenith-demo.gif`);
rmSync(frames, { recursive: true, force: true });
console.log(`${shots.length} frames`);
if (failures.length) { console.error(failures.join('\n')); process.exit(1); }
