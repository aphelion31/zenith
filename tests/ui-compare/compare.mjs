import { chromium } from 'playwright';
import { PNG } from 'pngjs';
import pixelmatch from 'pixelmatch';
import { mkdir, writeFile, appendFile } from 'node:fs/promises';

const routes = [
  '/', '/dashboards', '/dashboards/f/compare-folder', '/d/compare-dashboard/comparison-dashboard',
  '/dashboard/new', '/dashboard/import', `/explore?left=${encodeURIComponent(JSON.stringify({
    datasource: 'compare-testdata',
    queries: [{ refId: 'A', scenarioId: 'csv_content', csvContent: 'time,value\n2024-01-01T00:00:00Z,1\n2024-01-01T00:30:00Z,2' }],
    range: { from: '1704067200000', to: '1704070800000' },
  }))}`, '/alerting/list', '/alerting/new',
  '/alerting/notifications', '/alerting/silences', '/alerting/routes', '/library-panels',
  '/playlists', '/playlists/new', '/org', '/org/teams', '/admin/users', '/profile',
];
const servers = ['http://127.0.0.1:3001', 'http://127.0.0.1:3002'];
const captureTime = new Date();
const output = 'ui-comparison';
await mkdir(output, { recursive: true });
const wait = (milliseconds) => new Promise((resolve) => setTimeout(resolve, milliseconds));
const browser = await chromium.launch({
  headless: true,
  args: ['--disable-gpu', '--disable-lcd-text', '--disable-skia-runtime-opts',
    '--disable-threaded-animation', '--disable-threaded-scrolling', '--disable-features=PaintHolding'],
});
const rows = [];
try {
  for (const theme of ['dark', 'light']) {
    for (const width of [1440, 390]) {
      const contexts = [];
      for (const baseURL of servers) {
        const context = await browser.newContext({ baseURL, viewport: { width, height: 900 }, colorScheme: theme, timezoneId: 'UTC' });
        await context.clock.setFixedTime(captureTime);
        await context.addInitScript(() => {
          let seed = 123456789;
          Math.random = () => {
            seed = (Math.imul(seed, 1664525) + 1013904223) >>> 0;
            return seed / 4294967296;
          };
        });
        const login = await context.request.post('/login', { data: { user: 'admin', password: process.env.GRAFANA_ADMIN_PASSWORD } });
        if (!login.ok()) throw new Error(`Login failed at ${baseURL}: ${login.status()}`);
        const preference = await context.request.put('/api/user/preferences', { data: { theme, timezone: 'utc' } });
        if (!preference.ok()) throw new Error(`Preference update failed at ${baseURL}: ${preference.status()}`);
        contexts.push(context);
      }
      try {
        for (const [index, route] of routes.entries()) {
          const id = `${String(index).padStart(2, '0')}-${theme}-${width}`;
          console.log(`Comparing ${id} ${route}`);
          const images = [];
          const observations = [];
          for (let side = 0; side < contexts.length; side++) {
            const page = await contexts[side].newPage();
            const errors = [];
            const requests = [];
            page.on('console', (message) => { if (message.type() === 'error') errors.push(message.text()); });
            page.on('pageerror', (error) => errors.push(error.message));
            page.on('response', (response) => { if (response.status() >= 400) requests.push(`${response.status()} ${response.url()}`); });
            page.on('requestfailed', (request) => requests.push(`failed ${request.url()}`));
            const external = new Set();
            page.on('request', (request) => {
              const url = new URL(request.url());
              if (url.origin !== servers[side] && ['http:', 'https:'].includes(url.protocol)) {
                external.add(`${url.origin}${url.pathname}`);
              }
            });
            await page.route('**/*', async (route) => {
              const url = new URL(route.request().url());
              if (['http:', 'https:'].includes(url.protocol) && url.origin !== servers[side]) {
                await route.abort('blockedbyclient');
              } else {
                await route.continue();
              }
            });
            try {
              await page.goto(route, { waitUntil: 'domcontentloaded', timeout: 30000 });
              await page.waitForLoadState('networkidle', { timeout: 5000 }).catch(() => {});
              await page.addStyleTag({ content: '*,*::before,*::after{animation:none!important;transition:none!important;caret-color:transparent!important} svg *{animation:none!important;transition:none!important}' });
              await page.evaluate(() => {
                document.querySelectorAll('svg').forEach((svg) => svg.pauseAnimations());
              });
              await page.evaluate(() => document.fonts.ready);
              await wait(3000);
              const path = `${output}/${id}-${side}.png`;
              let image = await page.screenshot({ animations: 'disabled' });
              for (let attempt = 0; attempt < 5; attempt++) {
                await wait(500);
                const next = await page.screenshot({ animations: 'disabled' });
                if (next.equals(image)) break;
                image = next;
              }
              const control = await page.screenshot({ animations: 'disabled' });
              await writeFile(`${output}/${id}-${side}-control.png`, control);
              const geometry = await page.evaluate(() => [[21, 15], [1338, 313], [1394, 313]].map(([x, y]) => {
                const element = document.elementFromPoint(x, y);
                if (!element) return null;
                const rect = element.getBoundingClientRect();
                const style = getComputedStyle(element);
                return { tag: element.tagName, className: element.getAttribute('class'),
                  rect: [rect.x, rect.y, rect.width, rect.height], transform: style.transform,
                  opacity: style.opacity, borderRadius: style.borderRadius, color: style.color };
              }));
              await writeFile(`${output}/${id}-${side}-geometry.json`, JSON.stringify(geometry, null, 2));
              await writeFile(path, image);
              images.push(PNG.sync.read(image));
            } catch (error) {
              errors.push(`navigation: ${error.message}`);
              images.push(null);
            }
            observations.push({ errors, requests, external: [...external] });
            await page.close();
          }
          let pixels = null;
          if (images.every(Boolean)) {
            const diff = new PNG({ width: images[0].width, height: images[0].height });
            pixels = pixelmatch(images[0].data, images[1].data, diff.data, diff.width, diff.height, { threshold: 0, includeAA: true });
            await writeFile(`${output}/${id}-diff.png`, PNG.sync.write(diff));
          }
          rows.push({ route, theme, width, pixels, observations });
          await writeFile(`${output}/report.json`, JSON.stringify(rows, null, 2));
        }
      } finally {
        await Promise.all(contexts.map((context) => context.close()));
      }
    }
  }
} finally {
  await browser.close();
}
rows.sort((a, b) => (b.pixels ?? Infinity) - (a.pixels ?? Infinity));
const lines = ['| Page | Theme | Width | Different pixels | Failed or external requests (reference / candidate) | Console errors (reference / candidate) |', '| --- | --- | ---: | ---: | ---: | ---: |'];
for (const row of rows) {
  lines.push(`| ${row.route} | ${row.theme} | ${row.width} | ${row.pixels ?? 'capture failed'} | ${row.observations.map((o) => o.requests.length).join(' / ')} | ${row.observations.map((o) => o.errors.length).join(' / ')} |`);
}
await writeFile(`${output}/report.md`, lines.join('\n') + '\n');
if (process.env.GITHUB_STEP_SUMMARY) await appendFile(process.env.GITHUB_STEP_SUMMARY, lines.join('\n') + '\n');
if (rows.some((row) => row.pixels !== 0)) process.exitCode = 1;
