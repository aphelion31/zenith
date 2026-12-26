// Purpose: Prove in the real interface that the panel options marked `upstream` in
// docs/parity/panel-options.tsv change what a panel does: each panel is opened with and without its
// option, and the two have to differ in picture, outside addresses asked or browser storage.
// Caller: .github/workflows/ui-options.yml. Dependencies: playwright, a signed-in base address in ZENITH_URL.
// Side effects: saves dashboards in that Zenith, writes ui-options/. Fails when a row shows no difference.
import { mkdir, readFile, writeFile } from 'node:fs/promises';
import pixelmatch from 'pixelmatch';
import { chromium } from 'playwright';
import { PNG } from 'pngjs';

const base = process.env.ZENITH_URL;
const fixtures = JSON.parse(await readFile('src/ui/dashboards/option_fixtures.json', 'utf8'));
const rows = (await readFile('docs/parity/panel-options.tsv', 'utf8'))
  .split('\n')
  .map((line) => line.split('\t'))
  .filter((cells) => cells[2] === 'upstream')
  .map(([kind, option, , tries, extra]) => ({ kind, option, tries: JSON.parse(tries), extra: JSON.parse(extra) }));

// What a row needs besides the list: another value, a setting beside it, something kept in the browser.
const special = {
  'logs options.controlsStorageKey': { value: 'zz', extra: { 'options.showControls': true }, storage: { 'zz.controlsExpanded': 'true' } },
  'logstable options.fieldSelectorWidth': { value: 500 },
  // The buttons to filter are in the tooltip that a click keeps open.
  'barchart fieldConfig.defaults.filterable': { value: true, click: true },
  // The text for no value shows where a legend has nothing to count.
  'histogram fieldConfig.defaults.noValue': { extra: { 'options.legend': { showLegend: true, displayMode: 'table', placement: 'bottom', calcs: ['lastNotNull'] } } },
  'geomap options.basemap.config.flavor#protomaps': { value: 'dark', extra: { 'options.basemap.config.server': 'https://zz.example/pm/' } },
  'geomap options.basemap.config.delivery#protomaps': { value: 'zxy', extra: { 'options.basemap.config.server': 'https://zz.example/pm/' } },
  'geomap options.basemap.config.server#protomaps': { value: 'https://zz.example/pm/' },
  // Labels need tiles, which the map that comes with the frontend has.
  'geomap options.basemap.config.showLabels#protomaps': { value: false, extra: { 'options.basemap.config.server': 'https://zz.example/pm/', 'options.basemap.config.delivery': 'zxy', 'options.view': { id: 'coords', lat: -2, lon: 115, zoom: 4 } } },
  'geomap options.basemap.config.accessToken#maplibre': { value: 'zz', extra: { 'options.basemap.config.url': 'mapbox://styles/zz/zz' } },
};

const background = { id: 'bg', type: 'background', paint: { 'background-color': '#ff0000' } };
// A Protomaps style with one label, and a vector tile with one place for it to name.
const label = { id: 'zz', type: 'symbol', source: 'protomaps', 'source-layer': 'places', layout: { 'text-field': 'ZZZZ', 'text-size': 40 }, paint: { 'text-color': '#ffffff' } };
const style = JSON.stringify({ version: 8, sources: {}, layers: [background] });
const labelled = JSON.stringify({ version: 8, sources: { protomaps: { type: 'vector', tiles: [] } }, layers: [background, label] });
// Tile { layer { version 2, name "places", feature { point at the middle }, extent 4096 } }
const tile = Buffer.from('1a187802' + '0a06706c61636573' + '12091801220509802080 20'.replaceAll(' ', '') + '288020', 'hex');
const square = { type: 'Polygon', coordinates: [[[80, -30], [140, -30], [140, 20], [80, 20], [80, -30]]] };
const geojson = JSON.stringify({ type: 'FeatureCollection', features: [{ type: 'Feature', id: 'Jakarta', properties: { name: 'zz' }, geometry: square }] });
const picture = '<svg xmlns="http://www.w3.org/2000/svg" width="80" height="80"><rect width="80" height="80" fill="red"/></svg>';
const feed = `<?xml version="1.0"?><rss version="2.0" xmlns:media="http://search.yahoo.com/mrss/"><channel><item><title>zz</title><link>https://zz.example/a</link><pubDate>Mon, 01 Jan 2024 00:00:00 GMT</pubDate><description>zz</description><meta property="og:image" content="https://zz.example/p.svg"/><media:content url="https://zz.example/p.svg" medium="image"/></item></channel></rss>`;

function answer(url) {
  if (url.includes('geojson')) return { contentType: 'application/json', body: geojson };
  if (url.includes('/pm/styles/')) return { contentType: 'application/json', body: labelled };
  if (url.endsWith('.mvt')) return { contentType: 'application/x-protobuf', body: tile };
  if (url.endsWith('.json')) return { contentType: 'application/json', body: style };
  if (url.endsWith('.svg')) return { contentType: 'image/svg+xml', body: picture };
  if (url.includes('feed')) return { contentType: 'application/rss+xml', body: feed };
  return { status: 404, body: '' };
}

function set(panel, path, value) {
  const keys = path.split('#')[0].split('.');
  let at = panel;
  keys.slice(0, -1).forEach((key, i) => {
    at[key] ??= /^\d+$/.test(keys[i + 1]) ? [] : {};
    at = at[key];
  });
  at[keys.at(-1)] = value;
}

// Options that name an outside address are given one that is answered here.
function outside(value) {
  if (typeof value !== 'string') return value;
  if (value.startsWith('https://example.invalid/')) return value.replace('example.invalid', 'zz.example');
  return value;
}

await mkdir('ui-options', { recursive: true });
const browser = await chromium.launch({ channel: 'chrome' });

async function api(request, path, data) {
  const reply = await request.post(base + path, { data });
  if (!reply.ok() && reply.status() !== 409) throw new Error(`${path}: ${reply.status()} ${await reply.text()}`);
}

async function look(row, panel, name) {
  const context = await browser.newContext({ baseURL: base, viewport: { width: 1200, height: 700 }, reducedMotion: 'reduce' });
  await context.addInitScript((kept) => Object.entries(kept).forEach(([k, v]) => localStorage.setItem(k, v)), row.storage ?? {});
  const asked = new Set();
  await context.route((url) => !url.href.startsWith(base), (route) => {
    asked.add(route.request().url());
    return route.fulfill({ ...answer(route.request().url()), headers: { 'access-control-allow-origin': '*' } });
  });
  // Two of the options sit behind a feature flag of the interface.
  await context.route('**/ofrep/v1/evaluate/flags**', async (route) => {
    const reply = await route.fetch();
    const body = await reply.json();
    const on = ['grafana.newTextPanel', 'grafana.geomapProtomapsBasemap'];
    body.flags = [...(body.flags ?? []).filter((f) => !on.includes(f.key)), ...on.map((key) => ({ key, value: true, reason: 'STATIC', variant: 'on' }))];
    await route.fulfill({ json: body });
  });
  await api(context.request, '/api/dashboards/db', {
    overwrite: true,
    dashboard: { uid: 'zzoptions', title: 'Options', time: { from: '2023-11-14T22:13:20Z', to: '2023-11-14T23:13:20Z' }, panels: [panel] },
  });
  const page = await context.newPage();
  // What the panel complained about, to tell why nothing was drawn.
  page.on('console', (m) => ['warning', 'error'].includes(m.type()) && console.log(name, m.type(), m.text().slice(0, 300)));
  page.on('pageerror', (e) => console.log(name, 'thrown', e.message));
  page.on('response', (r) => (r.status() >= 400 || r.url().includes('/public/maps/')) && console.log(name, r.status(), r.url().replace(base, '')));
  await page.goto('/d/zzoptions/options?viewPanel=panel-1&kiosk', { waitUntil: 'load', timeout: 60000 });
  await page.waitForLoadState('networkidle', { timeout: 15000 }).catch(() => {});
  await page.locator('#pageContent').waitFor({ timeout: 20000 });
  await page.waitForTimeout(4000); // charts and maps draw after their data
  if (row.click) {
    await page.mouse.click(250, 500);
    await page.waitForTimeout(500);
  }
  // Only below the time picker, whose refresh button can still be turning.
  const clip = { x: 0, y: 60, width: 1200, height: 600 };
  const shot = await page.screenshot({ path: `ui-options/${name}.png`, clip, animations: 'disabled', caret: 'hide' });
  const stored = await page.evaluate(() => Object.keys(localStorage).sort());
  await context.close();
  console.log(name, 'asked', JSON.stringify([...asked]));
  return { shot, rest: JSON.stringify([[...asked].sort(), stored]) };
}

const setup = await browser.newContext();
await api(setup.request, '/api/datasources', { name: 'Options data', uid: 'zzoptions', type: 'testdata', isDefault: true });
await setup.close();

// The pixels that differ. A turning icon or a soft edge moves a few, an option moves many more.
function moved(a, b) {
  const [one, two] = [PNG.sync.read(a), PNG.sync.read(b)];
  return pixelmatch(one.data, two.data, null, one.width, one.height, { threshold: 0.1 });
}

const report = [];
for (const [i, row] of rows.entries()) {
  const own = special[`${row.kind} ${row.option}`] ?? {};
  const { extra: more, ...rest } = own;
  Object.assign(row, rest);
  const panel = structuredClone(fixtures[row.kind]);
  panel.type = row.kind;
  for (const [path, value] of Object.entries({ ...row.extra, ...more })) set(panel, path, outside(value));
  if (row.kind === 'news') panel.options.feedUrl = 'https://zz.example/feed.xml';
  const found = { kind: row.kind, option: row.option, changes: false };
  try {
    const name = `${i}-${row.kind}`;
    const plain = await look(row, panel, `${name}-without`);
    const again = await look(row, panel, `${name}-again`);
    for (const value of own.value !== undefined ? [own.value] : row.tries) {
      const changed = structuredClone(panel);
      set(changed, row.option, outside(value));
      const got = await look(row, changed, `${name}-with`);
      // Compared with how much the same panel differs from itself.
      const noise = moved(plain.shot, again.shot);
      const signal = moved(plain.shot, got.shot);
      Object.assign(found, { noise, signal });
      const picture = signal > noise * 3 + 50;
      if (picture || (plain.rest === again.rest && got.rest !== plain.rest)) {
        Object.assign(found, { changes: true, value, by: picture ? 'picture' : 'requests or storage' });
        break;
      }
    }
  } catch (e) {
    found.error = e.message.split('\n')[0];
  }
  console.log(JSON.stringify(found));
  report.push(found);
}
await browser.close();
await writeFile('ui-options/report.json', JSON.stringify(report, null, 2));
process.exit(report.length && report.every((r) => r.changes) ? 0 : 1);
