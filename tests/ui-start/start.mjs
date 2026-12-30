// Purpose: Open the main pages of a running Zenith in Chromium and keep a picture and the errors of each.
// Caller: .github/workflows/ui-start.yml. Dependencies: playwright, a signed-in base address in ZENITH_URL.
// Side effects: Writes ui-start/. Fails when a page does not draw or throws.
import { mkdir, writeFile } from 'node:fs/promises';
import { chromium } from 'playwright';

const base = process.env.ZENITH_URL;
const routes = ['/', '/dashboards', '/explore', '/alerting/list', '/connections/datasources', '/admin/users', '/admin/roles', '/org/teams'];
await mkdir('ui-start', { recursive: true });
const browser = await chromium.launch({ channel: 'chrome' });
const context = await browser.newContext({ baseURL: base, viewport: { width: 1440, height: 900 } });
// A rejected value that is no Error reaches `pageerror` as "Object", so say what it holds.
await context.addInitScript(() => addEventListener('unhandledrejection', (e) =>
  console.error('rejected', JSON.stringify(e.reason)?.slice(0, 400))));
const report = [];
for (const route of routes) {
  const page = await context.newPage();
  const found = { route, thrown: [], console: [], requests: [], drawn: false };
  page.on('pageerror', (e) => found.thrown.push(e.message));
  page.on('console', (m) => m.type() === 'error' && found.console.push(m.text()));
  page.on('response', (r) => r.status() >= 400 && found.requests.push(`${r.status()} ${r.url().replace(base, '')}`));
  page.on('request', (r) => !r.url().startsWith(base) && /^https?:/.test(r.url()) && found.requests.push(`external ${r.url()}`));
  try {
    await page.goto(route, { waitUntil: 'load', timeout: 60000 });
    await page.waitForLoadState('networkidle', { timeout: 15000 }).catch(() => {});
    // The page frame of the interface, not the loading picture or an error text.
    await page.locator('#pageContent').waitFor({ timeout: 20000 });
    // A page someone may not open falls back to the home page, which draws as well.
    const landed = new URL(page.url()).pathname;
    if (landed !== route) throw new Error(`landed on ${landed}`);
    if (route !== '/' && (await page.getByText('Jump back in').count())) throw new Error('shows the home page');
    for (const missing of ['Alerting is not enabled', 'requires at least one data source']) {
      if (await page.getByText(missing).count()) throw new Error(missing);
    }
    if (found.requests.some((r) => r.includes('/public/') || r.includes('/app/plugins/'))) throw new Error('a file is missing');
    found.drawn = true;
  } catch (e) {
    found.thrown.push(`open: ${e.message.split('\n')[0]}`);
  }
  await page.screenshot({ path: `ui-start/${route.replace(/\W+/g, '-').replace(/^-|-$/g, '') || 'home'}.png` });
  report.push(found);
  await page.close();
}
await browser.close();
const text = JSON.stringify(report, null, 2);
await writeFile('ui-start/report.json', text);
console.log(text);
process.exit(report.every((r) => r.drawn && !r.thrown.length) ? 0 : 1);
