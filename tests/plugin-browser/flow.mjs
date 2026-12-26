// Installs two self made plugins through the /plugins page of a running Zenith, sees them work in a
// real browser, updates and removes them. Caller: .github/workflows/plugin-browser.yml.
// Needs: ZENITH_URL (a signing proxy as superadmin), the `zip` command, playwright.
// Side effects: installs and removes plugins, makes a dashboard, writes plugin-browser/.
import { chromium } from 'playwright';
import { execFileSync } from 'node:child_process';
import { mkdirSync, writeFileSync } from 'node:fs';
import { join, resolve } from 'node:path';

const base = process.env.ZENITH_URL ?? 'http://127.0.0.1:3300';
const output = resolve('plugin-browser');

// An AMD module, as `@grafana/create-plugin` builds them.
const sources = {
  panel: (text) => `define(['@grafana/data', 'react'], function (data, React) {
    return { plugin: new data.PanelPlugin(function () { return React.createElement('div', null, ${JSON.stringify(text)}); }) };
  });`,
  app: (text) => `define(['@grafana/data', 'react'], function (data, React) {
    var page = function () { return React.createElement('div', null, ${JSON.stringify(text)}); };
    return { plugin: new data.AppPlugin().setRootPage(page) };
  });`,
};

function zipped(kind, version) {
  const id = `acme-hello-${kind}`;
  const folder = join(output, `${kind}-${version}`, id);
  mkdirSync(folder, { recursive: true });
  writeFileSync(join(folder, 'plugin.json'), JSON.stringify({ id, type: kind, name: `Hello ${kind}`, info: { version } }));
  writeFileSync(join(folder, 'module.js'), sources[kind](`hello from the ${kind} ${version}`));
  execFileSync('zip', ['-qr', `../${id}.zip`, id], { cwd: join(folder, '..') });
  return join(folder, '..', `${id}.zip`);
}

// The Chrome the runner already has, so nothing has to be downloaded.
const browser = await chromium.launch({ channel: 'chrome' });
const page = await browser.newPage({ baseURL: base });
const console_ = [];
page.on('console', (message) => console_.push(`${message.type()} ${message.text()}`));
page.on('pageerror', (error) => console_.push(`pageerror ${error.message}`));

const see = (text) => page.getByText(text, { exact: false }).first().waitFor({ timeout: 30_000 });

async function upload(kind, version) {
  await page.goto('/plugins');
  await page.locator('input[type=file]').setInputFiles(zipped(kind, version));
  await see(`Hello ${kind} (acme-hello-${kind}) ${version}`);
}

try {
  await upload('panel', '1.0.0');
  const saved = await page.request.post('/api/dashboards/db', { data: { overwrite: true, dashboard: {
    uid: 'plugin-flow', title: 'Plugin flow', schemaVersion: 39,
    panels: [{ id: 1, title: 'Hello', type: 'acme-hello-panel', gridPos: { h: 8, w: 12, x: 0, y: 0 } }] } } });
  if (!saved.ok()) throw new Error(`the dashboard was refused: ${saved.status()}`);
  await page.goto('/d/plugin-flow');
  await see('hello from the panel 1.0.0');

  await upload('panel', '1.1.0');
  await page.goto('/d/plugin-flow');
  await see('hello from the panel 1.1.0');

  await upload('app', '1.0.0');
  await page.getByRole('button', { name: 'Enable', exact: true }).click();
  await page.getByRole('button', { name: 'Disable', exact: true }).waitFor({ timeout: 30_000 });
  await page.goto('/a/acme-hello-app');
  await see('hello from the app 1.0.0');

  for (const kind of ['app', 'panel']) {
    await page.goto('/plugins');
    await see(`acme-hello-${kind}`);
    await page.getByRole('button', { name: 'Remove', exact: true }).first().click();
    await page.getByRole('dialog').getByRole('button', { name: 'Remove', exact: true }).click();
    await page.getByText(`acme-hello-${kind}`).waitFor({ state: 'detached', timeout: 30_000 });
  }
  const gone = await page.request.get('/public/plugins/acme-hello-panel/module.js');
  if (gone.status() !== 404) throw new Error(`a removed plugin is still served: ${gone.status()}`);
  console.log('the plugins were installed, used, updated and removed');
} catch (error) {
  await page.screenshot({ path: join(output, 'failure.png') });
  console.log(console_.slice(-40).join('\n'));
  // Also as an annotation, which the run shows without its log.
  const told = [error.message, page.url(), (await page.locator('body').innerText()).slice(0, 600),
    ...console_.filter((line) => /error|warn|plugin/i.test(line)).slice(-12).map((line) => line.slice(0, 300))];
  console.log(`::error::${told.join('\n').replaceAll('%', '%25').replaceAll('\n', '%0A')}`);
  throw error;
} finally {
  await browser.close();
}
