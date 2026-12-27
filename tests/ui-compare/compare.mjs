import { chromium } from 'playwright';
import { PNG } from 'pngjs';
import pixelmatch from 'pixelmatch';
import { mkdir, readFile, writeFile, appendFile } from 'node:fs/promises';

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
const servers = ['http://127.0.0.1:3001', 'http://127.0.0.1:3300'];
const captureTime = new Date();
// Elements Zenith leaves out on purpose. They are hidden on both sides, so the rest of the page is
// still compared to the pixel.
const exceptions = [
  // The upstream feedback form is not a Zenith support channel (src/boot.rs).
  'button[aria-label="Give feedback on the new dashboard editing experience"]',
];
const output = 'ui-comparison';
await mkdir(output, { recursive: true });
const wait = (milliseconds) => new Promise((resolve) => setTimeout(resolve, milliseconds));
const browser = await chromium.launch({
  headless: true,
  channel: 'chrome',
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
        if (baseURL === servers[0]) {
          const login = await context.request.post('/login', { data: { user: process.env.GRAFANA_ADMIN_USER, password: process.env.GRAFANA_ADMIN_PASSWORD } });
          if (!login.ok()) throw new Error(`Login failed at ${baseURL}: ${login.status()}`);
          const preference = await context.request.put('/api/user/preferences', { data: { theme, timezone: 'utc' } });
          if (!preference.ok()) throw new Error(`Preference update failed at ${baseURL}: ${preference.status()}`);
        } else {
          await context.request.put('/api/user/preferences', { data: { theme, timezone: 'utc' } });
        }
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
            let visibleText = [];
            const errors = [];
            const requests = [];
            const crashes = [];
            page.on('console', (message) => { if (message.type() === 'error') errors.push(message.text()); });
            page.on('pageerror', (error) => { errors.push(error.message); crashes.push(error.message); });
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
              // The list of visited pages is written when a tab closes, so what the home page
              // shows of it depends on timing. Both sides read an empty one.
              if (url.pathname.includes('/user-storage/grafana-page-history')) {
                await route.fulfill({ status: 404, json: { kind: 'Status', code: 404 } });
              } else if (['http:', 'https:'].includes(url.protocol) && url.origin !== servers[side]) {
                await route.abort('blockedbyclient');
              } else {
                await route.continue();
              }
            });
            if (side === 0) {
              await page.route('http://127.0.0.1:3300/**', (route) => route.continue());
            }
            try {
              await page.goto(route, { waitUntil: 'domcontentloaded', timeout: 30000 });
              await page.waitForLoadState('networkidle', { timeout: 5000 }).catch(() => {});
              await page.addStyleTag({ content: '*,*::before,*::after{animation:none!important;transition:none!important;caret-color:transparent!important} svg *{animation:none!important;transition:none!important}' });
              await page.addStyleTag({ content: `${exceptions.join(',')}{display:none!important}` });
              await page.evaluate(() => {
                document.querySelectorAll('svg').forEach((svg) => svg.pauseAnimations());
              });
              await page.evaluate(() => document.fonts.ready);
              await wait(3000);
              if (side === 0) {
                const logoPage = await contexts[1].newPage();
                await logoPage.goto('/', { waitUntil: 'domcontentloaded' });
                const logo = await logoPage.locator('img[alt="Zenith"]').first().getAttribute('src').catch(() => null);
                await logoPage.close();
                if (logo) await page.evaluate((src) => { window.__zenithLogo = new URL(src, 'http://127.0.0.1:3300').href; }, logo);
                await page.evaluate(() => {
                  document.querySelectorAll('img').forEach((img) => {
                    if (window.__zenithLogo && /grafana.*(logo|icon)|(logo|icon).*grafana/i.test(`${img.src} ${img.alt}`)) {
                      img.src = window.__zenithLogo;
                    }
                  });
                  const walker = document.createTreeWalker(document.body, NodeFilter.SHOW_TEXT);
                  while (walker.nextNode()) walker.currentNode.nodeValue = walker.currentNode.nodeValue.replace(/Grafana(?!\.com)/g, 'Zenith');
                });
                await page.evaluate(() => Promise.all([...document.images].map((img) => img.decode().catch(() => {}))));
              }
              const text = await page.locator('body').innerText();
              visibleText = text.split('\n').map((line) => line.trim()).filter(Boolean);
              const path = `${output}/${id}-${side}.png`;
              let image = await page.screenshot({ animations: 'disabled' });
              for (let attempt = 0; attempt < 5; attempt++) {
                await wait(500);
                const next = await page.screenshot({ animations: 'disabled' });
                if (next.equals(image)) break;
                image = next;
              }
              await writeFile(path, image);
              images.push(PNG.sync.read(image));
            } catch (error) {
              errors.push(`navigation: ${error.message}`);
              images.push(null);
            }
            observations.push({ errors, requests, crashes, external: [...external], text: visibleText ?? [] });
            await page.close();
          }
          let pixels = null;
          if (images.every(Boolean)) {
            const diff = new PNG({ width: images[0].width, height: images[0].height });
            pixels = pixelmatch(images[0].data, images[1].data, diff.data, diff.width, diff.height, { threshold: 0, includeAA: true });
            await writeFile(`${output}/${id}-diff.png`, PNG.sync.write(diff));
          }
          const referenceText = new Set(observations[0].text);
          const candidateText = new Set(observations[1].text);
          const onlyReference = [...referenceText].filter((line) => !candidateText.has(line));
          const onlyZenith = [...candidateText].filter((line) => !referenceText.has(line));
          const normal = (entry) => entry.replaceAll(servers[0], '').replaceAll(servers[1], '');
          const referenceRequests = new Set(observations[0].requests.map(normal));
          // The two builds name and pack their chunks differently, so only the message of an error
          // is compared, not its stack.
          const message = (entry) => normal(entry).split('\n')[0];
          const referenceErrors = new Set(observations[0].errors.map(message));
          const zenithRequests = observations[1].requests.filter((entry) => !referenceRequests.has(normal(entry)));
          const zenithErrors = observations[1].errors.filter((entry) => !referenceErrors.has(message(entry)));
          rows.push({ route, theme, width, pixels, onlyReference, onlyZenith, zenithRequests, zenithErrors, observations });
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
const lines = ['| Page | Theme | Width | Different pixels | Zenith-only failed requests | Zenith-only errors |', '| --- | --- | ---: | ---: | ---: | ---: |'];
for (const row of rows) {
  lines.push(`| ${row.route} | ${row.theme} | ${row.width} | ${row.pixels ?? 'capture failed'} | ${row.zenithRequests.length} | ${row.zenithErrors.length} |`);
}
await writeFile(`${output}/report.md`, lines.join('\n') + '\n');
if (process.env.GITHUB_STEP_SUMMARY) await appendFile(process.env.GITHUB_STEP_SUMMARY, lines.join('\n') + '\n');
// Red means something got worse: a page that could not be captured, that crashed only on Zenith,
// or that differs by more than the limit recorded for it. Rendering noise between equal Grafana
// servers was at most 27 pixels, so a page without a limit of its own is allowed 40.
const limits = JSON.parse(await readFile(new URL('limits.json', import.meta.url)));
const failures = [];
for (const row of rows) {
  const where = `${row.route.split('?')[0]} ${row.theme} ${row.width}`;
  const limit = limits[row.route.split('?')[0]]?.[row.width] ?? 40;
  const crashes = row.observations[1].crashes.filter((crash) => !row.observations[0].crashes.includes(crash));
  if (row.pixels === null) failures.push(`${where}: capture failed`);
  else if (row.pixels > limit) failures.push(`${where}: ${row.pixels} pixels differ, limit ${limit}`);
  if (crashes.length) failures.push(`${where}: page error ${crashes[0].split('\n')[0]}`);
}
console.log(failures.join('\n') || 'Every page is within its limit');
if (process.env.GITHUB_STEP_SUMMARY) await appendFile(process.env.GITHUB_STEP_SUMMARY, `\n${failures.join('\n\n')}\n`);
if (failures.length) process.exitCode = 1;
