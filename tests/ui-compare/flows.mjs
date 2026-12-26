// Runs the same user flows on the reference and on Zenith, each checked through the API.
// Any failed flow fails the run. One that also fails on the reference has a wrong script.
import { chromium } from 'playwright';
import { mkdir, writeFile, appendFile } from 'node:fs/promises';

const servers = ['http://127.0.0.1:3001', 'http://127.0.0.1:3300'];
const output = 'ui-comparison';
await mkdir(output, { recursive: true });

async function json(page, path, options) {
  const response = await page.request.fetch(path, options);
  if (!response.ok()) throw new Error(`${path} answered ${response.status()}`);
  return response.json();
}

// The server applies a write after the click returns, so poll the API.
async function until(check, what) {
  for (let attempt = 0; attempt < 20; attempt++) {
    if (await check()) return;
    await new Promise((resolve) => setTimeout(resolve, 500));
  }
  throw new Error(`never saw ${what}`);
}

const button = (page, name) => page.getByRole('button', { name, exact: true });

// A dashboard of its own for each flow, so that one flow does not see what another changed.
async function board(page, uid, panel, extra) {
  await json(page, '/api/dashboards/db', { method: 'POST', data: { overwrite: true, dashboard: {
    uid, title: uid, schemaVersion: 39, timezone: 'utc',
    time: { from: '2024-01-01T00:00:00Z', to: '2024-01-01T01:00:00Z' },
    panels: [{ id: 1, title: 'Two series', type: 'timeseries', gridPos: { h: 10, w: 24, x: 0, y: 0 },
      datasource: { type: 'testdata', uid: 'compare-testdata' },
      targets: [{ refId: 'A', scenarioId: 'csv_content',
        csvContent: 'time,low,high\n2024-01-01T00:00:00Z,1,8\n2024-01-01T00:30:00Z,2,9' }],
      ...panel }],
    ...extra,
  } } });
  await page.goto(`/d/${uid}`);
}

const stored = async (page, uid) => (await json(page, `/api/dashboards/uid/${uid}`)).dashboard;

async function save(page) {
  await page.getByRole('button', { name: /^Save( dashboard)?$/ }).first().click();
  await page.getByRole('dialog').getByRole('button', { name: /^Save$/ }).click();
}

const panels = (page) => page.locator('[data-testid^="data-testid Panel header"]');

async function counts(page, wanted) {
  await until(async () => (await panels(page).count()) === wanted, `${wanted} panels`);
}

// Copies the only panel with the keyboard shortcut of the panel under the pointer.
async function duplicate(page, uid) {
  await board(page, uid, {});
  await page.getByTestId('data-testid Edit dashboard button').click();
  await panels(page).first().hover();
  await page.keyboard.press('p');
  await page.keyboard.press('d');
  await counts(page, 2);
}

const flows = {
  async 'copy a panel and save'(page) {
    await duplicate(page, 'flow-copy');
    await save(page);
    await until(async () => (await stored(page, 'flow-copy')).panels.length === 2, 'two stored panels');
  },
  async 'take back and redo a change'(page) {
    await duplicate(page, 'flow-undo');
    await page.getByTestId('data-testid dashboard undo button').click();
    await counts(page, 1);
    await page.getByTestId('data-testid dashboard redo button').click();
    await counts(page, 2);
  },
  async 'copy a short link and follow it'(page) {
    await board(page, 'flow-link', {});
    await page.context().grantPermissions(['clipboard-read', 'clipboard-write']);
    // The link names the configured root address, so only its path and query are followed.
    const follow = async (step, wanted) => {
      let link = '';
      await until(async () => {
        link = await page.evaluate(() => navigator.clipboard.readText());
        return link.includes('/goto/');
      }, `a short link on the clipboard from the ${step}`).catch((error) => {
        throw new Error(`${error.message}, it holds "${link}"`);
      });
      const { pathname, search } = new URL(link);
      await page.evaluate(() => navigator.clipboard.writeText(''));
      await page.goto(pathname + search);
      await page.waitForURL(wanted);
    };
    await page.getByTestId('data-testid new share link-button').click();
    await follow('toolbar', /\/d\/flow-link\b.*from=2024-01-01/);
    // The drawer "Share internally" of the menu next to the button.
    await page.goto('/d/flow-link?shareView=link');
    await page.getByRole('radio', { name: 'Light' }).check({ force: true });
    await page.getByTestId('data-testid share internally copy url button').click();
    await follow('drawer', /theme=light/);
  },
  async 'jump to a panel from the content outline'(page) {
    const place = (id, title, y) => ({ id, title, type: 'text', gridPos: { h: 10, w: 24, x: 0, y }, options: { content: title } });
    await board(page, 'flow-outline', {}, { panels: [place(1, 'First panel', 0), place(2, 'Middle panel', 40), place(3, 'Last panel', 80)] });
    await page.getByRole('button', { name: /Content outline|^Outline$/ }).first().click();
    await page.getByText('Last panel', { exact: true }).first().click();
    const last = page.getByTestId('data-testid Panel header Last panel');
    await until(async () => {
      const at = await last.boundingBox().catch(() => null);
      return at !== null && at.y >= 0 && at.y < 900;
    }, 'the last panel in view');
  },
  async 'use a variable in a transformation'(page) {
    await board(page, 'flow-transform',
      { type: 'table', transformations: [{ id: 'filterFieldsByName', options: { include: { pattern: '^$series$' } } }] },
      { templating: { list: [{ name: 'series', type: 'custom', query: 'low,high', current: { text: 'low', value: 'low' } }] } });
    await page.getByRole('columnheader', { name: 'low' }).waitFor();
    if (await page.getByRole('columnheader', { name: 'high' }).count()) throw new Error('the other column is still shown');
  },
  async 'pan the time range on a panel'(page) {
    await board(page, 'flow-pan', {});
    const axis = await page.locator('.u-axis').first().boundingBox();
    await page.mouse.move(axis.x + axis.width * 0.5, axis.y + axis.height / 2);
    await page.mouse.down();
    await page.mouse.move(axis.x + axis.width * 0.25, axis.y + axis.height / 2, { steps: 10 });
    await page.mouse.up();
    await page.waitForURL(/from=2024-01-01T00(%3A|:)1/);
  },
  async 'isolate a series from the legend'(page) {
    await board(page, 'flow-isolate', {});
    const item = (name) => page.getByTestId(`data-testid VizLegend series ${name}`);
    const look = () => item('high').evaluate((node) => node.className);
    await item('low').waitFor();
    const shown = await look();
    await item('low').getByRole('button').last().click();
    await until(async () => (await look()) !== shown, 'the other series dimmed');
  },
  async 'change a series color from the legend'(page) {
    await board(page, 'flow-color', {});
    // The dashboard offers to save a legend color only while the panel is edited.
    await page.goto('/d/flow-color?editPanel=1');
    await page.getByRole('button', { name: 'Edit color for low' }).click();
    await page.getByRole('button', { name: /^red color$/i }).last().click();
    await page.keyboard.press('Escape');
    await save(page);
    await until(async () => JSON.stringify((await stored(page, 'flow-color')).panels[0].fieldConfig?.overrides ?? [])
      .includes('red'), 'the color override');
  },
  async 'order the legend by a heading'(page) {
    await board(page, 'flow-legend', { options: { legend: { displayMode: 'table', placement: 'bottom', showLegend: true, calcs: ['max'] } } });
    const heading = page.getByRole('columnheader', { name: 'Max' });
    await heading.click();
    await heading.and(page.locator('[aria-sort]')).waitFor();
    const first = await page.locator('tbody tr').first().innerText();
    await heading.click();
    await until(async () => (await page.locator('tbody tr').first().innerText()) !== first, 'the other order');
  },
  async 'zoom the time range on a panel'(page) {
    await board(page, 'flow-zoom', {});
    const area = await page.locator('.u-over').first().boundingBox();
    await page.mouse.move(area.x + area.width * 0.25, area.y + area.height / 2);
    await page.mouse.down();
    await page.mouse.move(area.x + area.width * 0.75, area.y + area.height / 2, { steps: 10 });
    await page.mouse.up();
    await page.waitForURL(/from=2024-01-01T00(%3A|:)1/);
  },
  async 'inspect the content of a table cell'(page) {
    const long = 'first part of a long value and the last part of it';
    await board(page, 'flow-cell', { type: 'table', fieldConfig: { defaults: { custom: { inspect: true } }, overrides: [] },
      targets: [{ refId: 'A', scenarioId: 'csv_content', csvContent: `message\n${long}` }] });
    await page.getByRole('gridcell').first().hover();
    await page.getByRole('button', { name: 'Inspect value' }).click();
    await page.getByRole('dialog').getByText(long).waitFor();
  },
  async 'add a second query to a panel'(page) {
    await board(page, 'flow-query', {});
    await page.goto('/d/flow-query?editPanel=1');
    await page.getByRole('button', { name: 'Add query' }).click();
    await save(page);
    await until(async () => (await stored(page, 'flow-query')).panels[0].targets.length === 2, 'two queries');
  },
  async 'edit panel and save dashboard'(page) {
    await page.goto('/d/compare-dashboard/comparison-dashboard?editPanel=1');
    const title = page.getByTestId('data-testid Panel editor option pane field input Title').locator('input').or(page.locator('input[value="Fixed data"]')).first();
    await title.fill('Edited data');
    await page.keyboard.press('Tab');
    await page.getByRole('button', { name: /^Save( dashboard)?$/ }).first().click();
    await page.getByRole('dialog').getByRole('button', { name: /^Save$/ }).click();
    await until(async () => (await json(page, '/api/dashboards/uid/compare-dashboard'))
      .dashboard.panels[0].title === 'Edited data', 'the new panel title');
  },
  async 'change a variable'(page) {
    await page.goto('/d/compare-dashboard/comparison-dashboard');
    await page.locator('[data-testid*="Variable Value DropDown"]').first().click();
    await page.getByRole('option', { name: 'prod' }).click();
    await page.waitForURL(/var-environment=prod/);
  },
  async 'run a query in Explore'(page) {
    const left = { datasource: 'compare-testdata', queries: [{ refId: 'A', scenarioId: 'random_walk' }], range: { from: 'now-1h', to: 'now' } };
    await page.goto(`/explore?left=${encodeURIComponent(JSON.stringify(left))}`);
    await page.getByRole('button', { name: /Run query/i }).first().click();
    await page.locator('.uplot').first().waitFor();
  },
  async 'rename an alert rule'(page) {
    await page.goto('/alerting/compare-alert/edit');
    await page.locator('input[name="name"]').fill('Renamed alert');
    await page.getByRole('button', { name: /^Save( rule)?( and exit)?$/ }).first().click();
    await until(async () => (await json(page, '/api/v1/provisioning/alert-rules/compare-alert'))
      .title === 'Renamed alert', 'the new rule title');
  },
  async 'create a silence'(page) {
    await page.goto('/alerting/silence/new?alertmanager=grafana&matcher=alertname%3Dflow');
    await page.locator('textarea[name="comment"]').fill('flow silence');
    await page.getByRole('button', { name: /Save silence|^Submit$/ }).click();
    await until(async () => (await json(page, '/api/alertmanager/grafana/api/v2/silences'))
      .some((silence) => silence.comment === 'flow silence'), 'the silence');
  },
  async 'create a folder'(page) {
    await page.goto('/dashboards');
    await page.getByTestId('data-testid CreateNewButton New button').click();
    await page.getByRole('menuitem', { name: 'New folder' }).click();
    await page.locator('input[name="folderName"]').fill('Flow folder');
    await button(page, 'Create').click();
    await until(async () => (await json(page, '/api/folders'))
      .some((folder) => folder.title === 'Flow folder'), 'the folder');
  },
  async 'grant a team access to a folder'(page) {
    await json(page, '/api/teams', { method: 'POST', data: { name: 'Flow team' } });
    await page.goto('/dashboards/f/compare-folder');
    await page.getByRole('button', { name: 'Folder actions' }).click();
    await page.getByRole('menuitem', { name: 'Manage permissions' }).click();
    await page.getByRole('button', { name: /Add( a)? permission/i }).click();
    await page.getByRole('combobox', { name: 'Role to add new permission to' }).first().click();
    await page.getByRole('option', { name: 'Team' }).click();
    await page.getByTestId('teamPicker').click();
    await page.getByText('Flow team', { exact: true }).last().click();
    await button(page, 'Save').click();
    await until(async () => (await json(page, '/api/access-control/folders/compare-folder'))
      .some((entry) => entry.team === 'Flow team'), 'the team permission');
  },
};

const browser = await chromium.launch({ headless: true, channel: 'chrome' });
const results = [];
try {
  const contexts = [];
  for (const baseURL of servers) {
    const context = await browser.newContext({ baseURL, viewport: { width: 1440, height: 900 } });
    context.setDefaultTimeout(15000);
    if (baseURL === servers[0]) {
      const login = await context.request.post('/login', { data: { user: process.env.GRAFANA_ADMIN_USER, password: process.env.GRAFANA_ADMIN_PASSWORD } });
      if (!login.ok()) throw new Error(`Login failed at ${baseURL}: ${login.status()}`);
    }
    contexts.push(context);
  }
  for (const [name, flow] of Object.entries(flows)) {
    const result = { name, outcome: [], requests: [] };
    for (let side = 0; side < servers.length; side++) {
      const page = await contexts[side].newPage();
      const failed = [];
      page.on('response', async (response) => {
        if (response.status() < 400) return;
        const method = response.request().method();
        // Why a write was refused is what the report is read for.
        const why = method === 'GET' ? '' : (await response.text().catch(() => '')).slice(0, 300);
        failed.push(`${response.status()} ${method} ${response.url().replace(servers[side], '')} ${why}`.trim());
      });
      try {
        await flow(page);
        result.outcome.push('pass');
      } catch (error) {
        result.outcome.push(error.message.split('\n').slice(0, 3).join(' '));
        await page.screenshot({ path: `${output}/flow-${name.replaceAll(' ', '-')}-${side}.png` }).catch(() => {});
      }
      result.requests.push(failed);
      await page.close();
    }
    console.log(JSON.stringify(result));
    results.push(result);
  }
} finally {
  await browser.close();
}
const cell = (text) => text.replaceAll('|', '/');
const report = ['| Flow | Reference | Zenith |', '| --- | --- | --- |',
  ...results.map((r) => `| ${r.name} | ${cell(r.outcome[0])} | ${cell(r.outcome[1])} |`)].join('\n') + '\n';
await writeFile(`${output}/flows.json`, JSON.stringify(results, null, 2));
await writeFile(`${output}/flows.md`, report);
if (process.env.GITHUB_STEP_SUMMARY) await appendFile(process.env.GITHUB_STEP_SUMMARY, report);
// A failure on the reference is a broken script, which proves nothing about Zenith.
if (results.some((r) => r.outcome.some((outcome) => outcome !== 'pass'))) process.exitCode = 1;
