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

const header = (page, title) => page.getByTestId(`data-testid Panel header ${title}`);
const note = (id, title, y, content = title) =>
  ({ id, title, type: 'text', gridPos: { h: 6, w: 12, x: 0, y }, options: { content, mode: 'markdown' } });
const rowOf = (id, title, y) => ({ id, title, type: 'row', collapsed: false, panels: [], gridPos: { h: 1, w: 24, x: 0, y } });

async function edit(page) {
  await page.getByTestId('data-testid Edit dashboard button').click();
}

async function drag(page, from, to) {
  const a = await from.boundingBox();
  const b = await to.boundingBox();
  await page.mouse.move(a.x + a.width / 2, a.y + Math.min(a.height / 2, 12));
  await page.mouse.down();
  await page.mouse.move(b.x + b.width / 2, b.y + b.height / 2, { steps: 20 });
  await page.mouse.up();
}

// A dashboard with one row that carries its own variable and annotation query.
async function sectioned(page, uid) {
  const name = uid;
  const path = '/apis/dashboard.grafana.app/v2/namespaces/default/dashboards';
  await page.request.delete(`${path}/${name}`);
  const series = { kind: 'Panel', spec: { id: 1, title: 'In the row', description: '', links: [],
    data: { kind: 'QueryGroup', spec: { transformations: [], queryOptions: {}, queries: [{ kind: 'PanelQuery', spec: {
      refId: 'A', hidden: false, query: { kind: 'DataQuery', group: 'grafana-testdata-datasource', version: 'v0',
        datasource: { name: 'compare-testdata' }, spec: { scenarioId: 'random_walk', alias: '${colour}' } } } }] } },
    vizConfig: { kind: 'VizConfig', group: 'timeseries', version: '', spec: { options: {}, fieldConfig: { defaults: {}, overrides: [] } } } } };
  await json(page, path, { method: 'POST', data: { apiVersion: 'dashboard.grafana.app/v2', kind: 'Dashboard',
    metadata: { name }, spec: { title: name, tags: [], links: [], annotations: [], variables: [], cursorSync: 'Off',
      liveNow: false, preload: false, elements: { one: series },
      timeSettings: { timezone: 'utc', from: '2024-01-01T00:00:00Z', to: '2024-01-01T01:00:00Z', autoRefresh: '',
        autoRefreshIntervals: ['5s'], hideTimepicker: false, fiscalYearStartMonth: 0 },
      layout: { kind: 'RowsLayout', spec: { rows: [{ kind: 'RowsLayoutRow', spec: { title: 'Painted', collapse: false,
        variables: [{ kind: 'CustomVariable', spec: { name: 'colour', query: 'teal', current: { text: 'teal', value: 'teal' },
          options: [], multi: false, includeAll: false, hide: 'dontHide', skipUrlSync: false, allowCustomValue: true } }],
        annotations: [{ kind: 'AnnotationQuery', spec: { name: 'row marks', enable: true, hide: false, iconColor: 'red',
          query: { kind: 'DataQuery', group: 'grafana-testdata-datasource', version: 'v0',
            datasource: { name: 'compare-testdata' }, spec: { scenarioId: 'annotations', lines: 4 } } } }],
        layout: { kind: 'GridLayout', spec: { items: [{ kind: 'GridLayoutItem', spec: { x: 0, y: 0, width: 24, height: 8,
          element: { kind: 'ElementReference', name: 'one' } } }] } } } }] } } } } });
  await page.goto(`/d/${name}`);
}

// The layout the server stored, after the person saved.
const layout = async (page, name) =>
  (await json(page, `/apis/dashboard.grafana.app/v2/namespaces/default/dashboards/${name}`)).spec.layout;

async function group(page, into) {
  await page.getByRole('button', { name: 'Group panels' }).first().click();
  await page.getByRole('menuitem', { name: `Group into ${into}` }).click();
}

// Explore with one pane of the given series, a query for each.
async function explore(page, ...names) {
  const queries = names.map((name, i) => ({ refId: 'ABC'[i], scenarioId: 'csv_content',
    csvContent: `time,${name}\n2024-01-01T00:00:00Z,1\n2024-01-01T00:30:00Z,2`,
    datasource: { type: 'grafana-testdata-datasource', uid: 'compare-testdata' } }));
  const panes = { one: { datasource: 'compare-testdata', queries, range: { from: '1704067200000', to: '1704070800000' } } };
  await page.goto(`/explore?schemaVersion=1&panes=${encodeURIComponent(JSON.stringify(panes))}`);
  for (const name of names) await page.getByRole('button', { name, exact: true }).first().waitFor();
}

const flows = {
  async 'open the panel editor'(page) {
    await board(page, 'flow-editor', {});
    const times = [];
    for (let run = 0; run < 3; run++) {
      await page.goto('/d/flow-editor');
      await header(page, 'Two series').hover();
      const started = Date.now();
      await page.keyboard.press('e');
      await page.getByTestId('data-testid toggle-viz-picker').waitFor({ timeout: 60000 });
      times.push(Date.now() - started);
    }
    // The objects a deep copy of the panel's result walks, and whether the scene is among them.
    const { objects, holdsScene } = await page.evaluate(() => {
      const data = window.__grafanaSceneContext.state.body.state.grid.state.children[0].state.body.state.$data.state.data;
      const seen = new Set();
      const queue = [data];
      while (queue.length && seen.size < 200000) {
        const next = queue.pop();
        if (!next || typeof next !== 'object' || seen.has(next)) continue;
        seen.add(next);
        queue.push(...Object.values(next));
      }
      return { objects: seen.size, holdsScene: Boolean(data.request.scopedVars.__sceneObject.value.state) };
    });
    console.log(`panel editor of ${new URL(page.url()).port}: ${times.join(', ')} ms, ${objects} data objects`);
    if (holdsScene) throw new Error('the panel result holds the scene');
  },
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
      await page.waitForURL(wanted).catch(() => {
        throw new Error(`the link from the ${step} ends at ${page.url()}`);
      });
    };
    // The release build puts this id on both buttons together, whose middle is the menu's arrow.
    await page.getByTestId('data-testid new share link-button').getByRole('button', { name: 'Copy link' }).click();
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
  async 'use a variable of one row'(page) {
    await sectioned(page, 'flow-row-variable');
    await page.getByText('teal', { exact: true }).first().waitFor();
  },
  async 'show the annotations of one row'(page) {
    await sectioned(page, 'flow-row-annotation');
    await page.getByTestId('data-testid annotation-marker').first().waitFor();
  },
  async 'move a panel between rows'(page) {
    await board(page, 'flow-move', {}, { panels: [rowOf(1, 'Upper row', 0), note(2, 'Traveller', 1),
      rowOf(3, 'Lower row', 7), note(4, 'Resident', 8)] });
    await edit(page);
    await drag(page, header(page, 'Traveller'), header(page, 'Resident'));
    await save(page);
    await page.reload();
    await header(page, 'Traveller').waitFor();
    const lower = await page.getByText('Lower row', { exact: true }).first().boundingBox();
    const moved = await header(page, 'Traveller').boundingBox();
    if (moved.y <= lower.y) throw new Error('the panel is still above the lower row');
  },
  async 'select two panels and remove them'(page) {
    await board(page, 'flow-remove', {}, { panels: [note(1, 'Going', 0), note(2, 'Gone', 6), note(3, 'Staying', 12)] });
    await edit(page);
    await header(page, 'Going').click();
    await header(page, 'Gone').click({ modifiers: ['Shift'] });
    await page.getByTestId('data-testid EditPaneHeader delete panel').click();
    const confirm = page.getByTestId('data-testid Confirm Modal Danger Button');
    if (await confirm.isVisible().catch(() => false)) await confirm.click();
    await counts(page, 1);
    await header(page, 'Staying').waitFor();
  },
  async 'copy a panel to another dashboard'(page) {
    await board(page, 'flow-paste-to', {}, { panels: [note(1, 'Already here', 0)] });
    await board(page, 'flow-paste-from', {}, { panels: [note(1, 'Carried over', 0)] });
    await edit(page);
    await header(page, 'Carried over').hover();
    await page.keyboard.press('p');
    await page.keyboard.press('c');
    await page.goto('/d/flow-paste-to');
    await edit(page);
    await page.keyboard.press('p');
    await page.keyboard.press('v');
    await header(page, 'Carried over').waitFor();
    await counts(page, 2);
  },
  async 'write the built-in variables'(page) {
    await board(page, 'flow-builtin', {}, { panels: [note(1, 'Built in', 0, 'mode ${__theme.colors.mode} ns ${__namespace}')] });
    await page.getByText(/mode (light|dark) ns default/).waitFor();
    const answer = await json(page, '/api/ds/query', { method: 'POST', data: { from: 'now-1h', to: 'now', queries: [{
      refId: 'A', datasource: { type: 'prometheus', uid: 'compare-prometheus' }, instant: true,
      expr: 'vector($__rate_interval_ms)', intervalMs: 15000, maxDataPoints: 500 }] } });
    const [value] = answer.results.A.frames[0].data.values[1];
    if (value !== 60000) throw new Error(`the rate interval is ${value} ms`);
  },
  async 'filter a dashboard source'(page) {
    await board(page, 'flow-shared-filter', {}, {
      templating: { list: [{ name: 'filters', type: 'adhoc', datasource: { type: 'datasource', uid: '-- Dashboard --' },
        filters: [{ key: 'host', operator: '=', value: 'beta' }] }] },
      panels: [
        { id: 1, title: 'Source', type: 'table', gridPos: { h: 8, w: 12, x: 0, y: 0 },
          datasource: { type: 'testdata', uid: 'compare-testdata' },
          targets: [{ refId: 'A', scenarioId: 'csv_content', csvContent: 'host,value\nalpha,1\nbeta,2' }] },
        { id: 2, title: 'Reader', type: 'table', gridPos: { h: 8, w: 12, x: 12, y: 0 },
          datasource: { type: 'datasource', uid: '-- Dashboard --' },
          targets: [{ refId: 'A', panelId: 1, adHocFiltersEnabled: true }] },
      ] });
    const reader = page.locator('[data-viz-panel-key="panel-2"]');
    await reader.getByText('beta', { exact: true }).waitFor();
    await until(async () => (await reader.getByText('alpha', { exact: true }).count()) === 0, 'the other host gone');
  },
  async 'put tabs inside a row'(page) {
    await board(page, 'flow-nest', {}, { panels: [note(1, 'Nested', 0)] });
    await edit(page);
    await group(page, 'row');
    await group(page, 'tab');
    await save(page);
    await until(async () => {
      const stored = await layout(page, 'flow-nest');
      return stored.kind === 'RowsLayout' && stored.spec.rows[0].spec.layout.kind === 'TabsLayout';
    }, 'stored tabs inside the row');
    await page.reload();
    await header(page, 'Nested').waitFor();
  },
  async 'group two selected panels'(page) {
    await board(page, 'flow-group', {}, { panels: [note(1, 'First', 0), note(2, 'Second', 6), note(3, 'Apart', 12)] });
    await edit(page);
    await header(page, 'First').click();
    await header(page, 'Second').click({ modifiers: ['Shift'] });
    await page.getByRole('button', { name: 'Group into row' }).click();
    await save(page);
    await until(async () => {
      const stored = await layout(page, 'flow-group');
      return stored.kind === 'RowsLayout' &&
        stored.spec.rows.some((row) => row.spec.layout.spec.items.length === 2);
    }, 'a stored row of the two panels');
  },
  async 'filter the panels of one row'(page) {
    const path = '/apis/dashboard.grafana.app/v2/namespaces/default/dashboards';
    await page.request.delete(`${path}/flow-row-filter`);
    const panel = (id, expr) => ({ kind: 'Panel', spec: { id, title: expr, description: '', links: [],
      data: { kind: 'QueryGroup', spec: { transformations: [], queryOptions: {}, queries: [{ kind: 'PanelQuery', spec: {
        refId: 'A', hidden: false, query: { kind: 'DataQuery', group: 'prometheus', version: 'v0',
          datasource: { name: 'compare-prometheus' }, spec: { expr, range: true } } } }] } },
      vizConfig: { kind: 'VizConfig', group: 'timeseries', version: '', spec: { options: {}, fieldConfig: { defaults: {}, overrides: [] } } } } });
    const row = (title, element, variables) => ({ kind: 'RowsLayoutRow', spec: { title, collapse: false, variables,
      layout: { kind: 'GridLayout', spec: { items: [{ kind: 'GridLayoutItem', spec: { x: 0, y: 0, width: 24, height: 8,
        element: { kind: 'ElementReference', name: element } } }] } } } });
    const sent = [];
    page.on('request', (request) => {
      if (request.url().includes('/api/ds/query')) sent.push(...(request.postDataJSON()?.queries ?? []));
    });
    await json(page, path, { method: 'POST', data: { apiVersion: 'dashboard.grafana.app/v2', kind: 'Dashboard',
      metadata: { name: 'flow-row-filter' }, spec: { title: 'flow-row-filter', tags: [], links: [], annotations: [],
        variables: [], cursorSync: 'Off', liveNow: false, preload: false,
        elements: { one: panel(1, 'up'), two: panel(2, 'process_start_time_seconds') },
        timeSettings: { timezone: 'utc', from: 'now-5m', to: 'now', autoRefresh: '', autoRefreshIntervals: ['5s'],
          hideTimepicker: false, fiscalYearStartMonth: 0 },
        layout: { kind: 'RowsLayout', spec: { rows: [
          row('Filtered', 'one', [{ kind: 'AdhocVariable', group: 'prometheus', datasource: { name: 'compare-prometheus' },
            spec: { name: 'filters', filters: [{ key: 'job', operator: '=', value: 'nowhere' }], baseFilters: [],
              defaultKeys: [], hide: 'dontHide', skipUrlSync: false, allowCustomValue: true } }]),
          row('Open', 'two', []),
        ] } } } } });
    await page.goto('/d/flow-row-filter');
    const asked = (start) => sent.find((query) => query.expr?.startsWith(start));
    await until(() => asked('up') && asked('process_start'), 'both queries');
    if (!JSON.stringify(asked('up')).includes('nowhere')) throw new Error(`the row is not filtered: ${asked('up').expr}`);
    if (JSON.stringify(asked('process_start')).includes('nowhere')) throw new Error('the filter reached the other row');
  },
  async 'hide a query and add one in Explore'(page) {
    await explore(page, 'low', 'high');
    await page.getByRole('button', { name: 'Hide response' }).nth(1).click();
    await until(async () => (await button(page, 'high').count()) === 0, 'the hidden series gone');
    await button(page, 'low').first().waitFor();
    await page.getByRole('button', { name: 'Add query' }).click();
    await until(async () => (await page.getByRole('button', { name: 'Remove query' }).count()) === 3, 'a third query');
  },
  async 'split Explore and open the outline'(page) {
    await explore(page, 'low');
    // The browser remembers whether it was open, so it is closed or opened and then put back.
    const outline = page.getByRole('button', { name: 'Content outline' }).first();
    for (let turn = 0; turn < 2; turn++) {
      const wanted = (await outline.getAttribute('aria-expanded')) === 'true' ? 'false' : 'true';
      await outline.click();
      await until(async () => (await outline.getAttribute('aria-expanded')) === wanted, `the outline expanded ${wanted}`);
    }
    await page.getByRole('button', { name: 'Split the pane' }).click();
    await until(async () => (await page.getByRole('button', { name: 'Query inspector' }).count()) === 2, 'two panes');
    await until(() => Object.keys(JSON.parse(new URL(page.url()).searchParams.get('panes'))).length === 2,
      'both panes in the address');
  },
  async 'share Explore by a short link'(page) {
    await explore(page, 'low');
    await page.context().grantPermissions(['clipboard-read', 'clipboard-write']);
    await page.evaluate(() => navigator.clipboard.writeText(''));
    await page.getByRole('button', { name: 'Copy shortened URL' }).click();
    let link = '';
    await until(async () => (link = await page.evaluate(() => navigator.clipboard.readText())).includes('/goto/'), 'a short link');
    const { pathname, search } = new URL(link);
    await page.goto(pathname + search);
    await page.waitForURL(/\/explore\?.*panes=/);
    // The redirect names the configured root address, which is not the address of the reference here.
    const end = new URL(page.url());
    await page.goto(end.pathname + end.search);
    await button(page, 'low').first().waitFor();
  },
  async 'add an Explore query to a dashboard and open it again'(page) {
    await explore(page, 'low');
    await button(page, 'Add').click();
    await page.getByRole('menuitem', { name: 'Add to dashboard' }).click();
    await page.getByRole('dialog').getByRole('button', { name: 'Open dashboard' }).click();
    await page.waitForURL(/\/dashboard\/new|\/d\//);
    await panels(page).first().hover();
    await page.getByTestId('data-testid Panel menu New Panel').click();
    // An entry that goes somewhere is a link, and the others are menu items.
    await page.getByTestId('data-testid Panel menu item Explore').click();
    // The new dashboard was never saved, so leaving it asks first.
    await page.getByRole('dialog').getByRole('button', { name: 'Discard' }).click();
    await page.waitForURL(/\/explore\?.*csv_content/);
  },
  async 'board: move and zoom the time range'(page) {
    await board(page, 'flow-range', {});
    const time = (name) => page.getByTestId(`data-testid explore-toolbar-timepicker-${name}-button`).first();
    await time('move-backward').click();
    await page.waitForURL(/from=2023-12-31T23(%3A|:)[0-9]/);
    await time('move-forward').click();
    await page.waitForURL(/from=2024-01-01T00(%3A|:)00/);
    await time('zoom-out').click();
    await page.waitForURL(/from=2023-12-31T23(%3A|:)30/);
    // The same by the keys, which the list of shortcuts names.
    await page.keyboard.press('t');
    await page.keyboard.press('ArrowLeft');
    await page.waitForURL((url) => url.searchParams.get('from') < '2023-12-31T23:30');
    await page.keyboard.press('?');
    await page.getByRole('dialog').getByText('Shortcuts', { exact: true }).first().waitFor();
  },
  async 'board: type, pick, copy and paste a time range'(page) {
    await board(page, 'flow-typed', {});
    await page.context().grantPermissions(['clipboard-read', 'clipboard-write']);
    const open = () => page.getByTestId('data-testid TimePicker Open Button').first().click();
    const type = async (from, to, wanted) => {
      await open();
      await page.getByTestId('data-testid Time Range from field').fill(from);
      await page.getByTestId('data-testid Time Range to field').fill(to);
      await page.getByTestId('data-testid TimePicker submit button').click();
      await page.waitForURL((url) => url.searchParams.get('from').startsWith(wanted[0]) && url.searchParams.get('to').startsWith(wanted[1]));
    };
    await type('now-6h', 'now-1h', ['now-6h', 'now-1h']);
    await type('2024-01-01 00:10:00', 'now', ['2024-01-01T00:10', 'now']);
    await type('2024-01-01 00:10:00', '2024-01-01 00:50:00', ['2024-01-01T00:10', '2024-01-01T00:50']);
    await open();
    await page.getByTestId('data-testid TimePicker copy button').click();
    await page.keyboard.press('Escape');
    await open();
    await page.getByTestId('data-testid TimePicker Overlay Content').getByText('Last 5 minutes', { exact: true }).click();
    await page.waitForURL(/from=now-5m/);
    await open();
    await page.getByTestId('data-testid TimePicker paste button').click();
    await page.waitForURL(/from=2024-01-01T00(%3A|:)10/);
  },
  async 'board: refresh now, on a timer and automatically'(page) {
    await board(page, 'flow-refresh', {});
    await button(page, 'low').first().waitFor();
    let asked = 0;
    page.on('request', (request) => { if (request.url().includes('/api/ds/query')) asked += 1; });
    await page.getByTestId('data-testid RefreshPicker run button').first().click();
    await until(() => asked === 1, 'a query for the button');
    const every = async (name) => {
      await page.getByTestId('data-testid RefreshPicker interval button').first().click();
      await page.getByRole('menuitemradio', { name, exact: true }).or(page.getByRole('option', { name, exact: true }))
        .or(page.getByRole('menuitem', { name, exact: true })).first().click();
    };
    await every('5 seconds');
    await page.waitForURL(/refresh=5s/);
    const before = asked;
    await until(() => asked >= before + 1, 'a query for the timer');
    await every('Auto');
    await page.waitForURL(/refresh=auto/);
  },
  async 'board: kiosk mode hides the navigation and the controls'(page) {
    await board(page, 'flow-kiosk', {});
    const picker = page.getByTestId('data-testid TimePicker Open Button');
    const search = page.getByRole('button', { name: /Search/ });
    await search.first().waitFor();
    await page.goto('/d/flow-kiosk?kiosk');
    await picker.first().waitFor();
    if (await search.count()) throw new Error('the navigation is shown in kiosk mode');
    await page.goto('/d/flow-kiosk?kiosk&_dash.hideTimePicker=true');
    await button(page, 'low').first().waitFor();
    if (await picker.count()) throw new Error('the time range is shown though hidden');
    await page.keyboard.press('Escape');
    await search.first().waitFor();
  },
  async 'board: play a playlist'(page) {
    for (const uid of ['flow-play-one', 'flow-play-two']) await board(page, uid, {});
    const list = await json(page, '/api/playlists', { method: 'POST', data: { name: 'Flow playlist', interval: '5m',
      items: ['flow-play-one', 'flow-play-two'].map((value, i) => ({ type: 'dashboard_by_uid', value, title: value, order: i + 1 })) } });
    const start = async (...choices) => {
      await page.goto('/playlists');
      await page.getByRole('button', { name: /^Start playlist Flow playlist/ }).click();
      const dialog = page.getByRole('dialog');
      for (const choice of choices) await dialog.getByText(choice, { exact: true }).first().click();
      await dialog.getByRole('button', { name: /^Start/ }).click();
      await page.waitForURL(/\/d\/flow-play-one/);
    };
    const control = (name) => page.getByTestId(`data-testid playlist ${name} dashboard button`);
    await start('Normal');
    await control('next').click();
    await page.waitForURL(/\/d\/flow-play-two/);
    await control('previous').click();
    await page.waitForURL(/\/d\/flow-play-one/);
    await control('stop').click();
    await until(async () => (await control('next').count()) === 0, 'the playlist stopped');
    await start('Kiosk', 'Autofit');
    await until(() => /kiosk/.test(page.url()) && /autofitpanels/.test(page.url()), 'kiosk and fitted panels in the address');
    await page.request.delete(`/api/playlists/${list.uid}`);
  },
  async 'board: export as code'(page) {
    await board(page, 'flow-code', {});
    await page.context().grantPermissions(['clipboard-read', 'clipboard-write']);
    await page.getByRole('button', { name: 'Export dashboard' }).first().click();
    await page.getByRole('menuitem', { name: 'Export as code' }).click();
    const copied = async (what, check) => {
      await until(async () => {
        await page.getByRole('button', { name: 'Copy to clipboard' }).click();
        return check(await page.evaluate(() => navigator.clipboard.readText()));
      }, what);
    };
    await page.getByText('Advanced options', { exact: true }).click();
    await page.getByText('Classic', { exact: true }).click();
    await copied('the classic model', (text) => JSON.parse(text).schemaVersion > 0);
    await page.getByText('V2 Resource', { exact: true }).click();
    await copied('version 2 as JSON', (text) => text.startsWith('{') && Boolean(JSON.parse(text).spec?.elements));
    await page.getByText('YAML', { exact: true }).click();
    await copied('version 2 as YAML', (text) => /^apiVersion: dashboard\.grafana\.app\/v2/m.test(text));
    const first = await json(page, '/apis/dashboard.grafana.app/v1/namespaces/default/dashboards/flow-code');
    if (!first.spec.panels?.length) throw new Error('version 1 has no panels');
  },
  async 'board: variables by pattern, property and place'(page) {
    const custom = { type: 'custom', multi: true, includeAll: false };
    await board(page, 'flow-values', {}, { schemaVersion: 42,
      panels: [note(1, 'Values', 0, 'named ${letter:text}=${letter:value} first ${several.0} second ${several.1} team ${host.team}')],
      templating: { list: [
        { name: 'letter', type: 'query', datasource: { type: 'testdata', uid: 'compare-testdata' }, refresh: 1,
          query: { query: 'A.*', refId: 'V' }, definition: 'A.*', regex: '/(?<text>A)(?<value>[BC])/' },
        { ...custom, name: 'several', query: 'red,blue', options: [], current: { text: ['red', 'blue'], value: ['red', 'blue'] } },
        { ...custom, multi: false, name: 'host', valuesFormat: 'json', options: [],
          query: '[{"text":"web","value":"10.0.0.1","team":"ops"}]' }] } });
    await page.getByText('named A=B first red second blue team ops').waitFor();
    await page.goto('/d/flow-values?editview=variables');
    await page.getByRole('button', { name: 'Show usages' }).first().click();
    await page.getByRole('dialog').getByText(/Showing usages for/).first().waitFor();
  },
  async 'fan a panel out by series'(page) {
    const only = (refId, name) => ({ refId, scenarioId: 'csv_content',
      csvContent: `time,${name}\n2024-01-01T00:00:00Z,1\n2024-01-01T00:30:00Z,2` });
    await board(page, 'flow-fanout', { targets: [only('A', 'low'), only('B', 'high')] });
    await header(page, 'Two series').hover();
    await page.keyboard.press('v');
    await page.getByRole('radio', { name: 'By series' }).check({ force: true });
    await until(async () => (await page.locator('.u-wrap').count()) >= 2, 'one chart for each series');
  },
  async 'filter from the tooltip of a data point'(page) {
    await board(page, 'flow-point', { datasource: { type: 'prometheus', uid: 'compare-prometheus' },
      fieldConfig: { defaults: { filterable: true }, overrides: [] },
      targets: [{ refId: 'A', expr: 'up', range: true }] }, { time: { from: 'now-5m', to: 'now' },
      templating: { list: [{ name: 'filters', type: 'adhoc', enableGroupBy: true,
        filters: [{ key: 'job', operator: 'groupBy', value: '' }],
        datasource: { type: 'prometheus', uid: 'compare-prometheus' } }] } });
    const plot = page.locator('.u-over').first();
    const area = await plot.boundingBox();
    await plot.click({ position: { x: area.width - 8, y: area.height / 2 } });
    await page.getByTestId('data-testid viz-tooltip-footer-apply-filters-button').click();
    // The point's own value becomes a filter of the dashboard, which every panel on the source reads.
    await page.waitForURL(/var-filters=[^&]*job(%7C|\|)(%3D|=)(%7C|\|)/);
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
  const only = new RegExp(process.env.FLOWS || '');
  const chosen = Object.entries(flows).filter(([name]) => only.test(name));
  if (!chosen.length) throw new Error(`No flow is named like ${only}`);
  for (const [name, flow] of chosen) {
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
        const uid = /\/d\/([^/?]+)/.exec(page.url())?.[1];
        if (uid) {
          const stored = await page.request.get(`/apis/dashboard.grafana.app/v1/namespaces/default/dashboards/${uid}/dto`)
            .then((response) => response.json()).catch(() => null);
          (result.stored ??= [])[side] = stored?.spec?.templating;
        }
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
