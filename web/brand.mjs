// Purpose: Put Zenith's name where the interface's texts name the running product. Names of other
// Grafana products and of the company stay, and so do keys. Also takes out the mascot and the
// advertisements, and lets the texts upstream left in English be translated.
// Caller: web/build.sh <upstream source>. Dependencies: Node.
// Side effects: Rewrites public/locales/*/grafana.json, the English texts inside `t()` calls, the
// mascot pictures and the files named below. Fails when upstream no longer has what is replaced.
import { existsSync, readFileSync, readdirSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';

const locales = join(process.argv[2], 'public/locales');
// No site of that name is ours.
const foreign = (file, text) => {
  if (/\bZenith\.com\b/i.test(text)) throw new Error(`${file}: names a site that is not Zenith's`);
  return text;
};
// "Grafana.com" is the real site dashboards are imported from, so it keeps its name.
const product = /\bGrafana\b(?!\.com\b)(?![ -](Cloud|Labs|Enterprise|OnCall|Incident|IRM|SIFT|Assistant|Play|Alloy|Agent|Faro|Pro)\b)/g;
const named = (value) => {
  if (typeof value === 'string') return value.replace(product, 'Zenith');
  return Object.fromEntries(Object.entries(value).map(([key, inner]) => [key, named(inner)]));
};
for (const locale of readdirSync(locales)) {
  const file = join(locales, locale, 'grafana.json');
  // Some folders there hold texts of editions this build does not carry.
  if (!existsSync(file)) continue;
  writeFileSync(file, foreign(file, `${JSON.stringify(named(JSON.parse(readFileSync(file, 'utf8'))), null, 2)}\n`));
}

// English is not read from those files: each `t('key', 'text')` carries its own.
const call = /(\bt\(\s*'[\w.-]+',\s*)('(?:[^'\\\n]|\\.)*'|"(?:[^"\\\n]|\\.)*")/g;
const trans = /<Trans\b[\s\S]*?<\/Trans>/g;
for (const root of ['public/app', 'packages/grafana-ui/src']) {
  for (const name of readdirSync(join(process.argv[2], root), { recursive: true })) {
    if (!/\.tsx?$/.test(name) || /\.test\./.test(name)) continue;
    const file = join(process.argv[2], root, name);
    const before = readFileSync(file, 'utf8');
    const after = before
      .replace(call, (_, head, text) => head + text.replace(product, 'Zenith'))
      .replace(trans, (block) => block.replace(product, 'Zenith'));
    foreign(file, after);
    if (after !== before) writeFileSync(file, after);
  }
}

// Exact replacements. A miss means upstream moved and the advertisement or English is back.
const swap = (path, from, to) => {
  const file = join(process.argv[2], path);
  let text = readFileSync(file, 'utf8');
  if (!text.includes(from)) throw new Error(`${path}: no ${from}`);
  text = text.replaceAll(from, to);
  if (to.includes("t('zenithBrand.") && !/import \{[^}]*\bt\b[^}]*\} from '@grafana\/i18n'/.test(text)) {
    text = `import { t } from '@grafana/i18n';\n${text}`;
  }
  writeFileSync(file, text);
};
const said = (key, english) => `t('zenithBrand.${key}', '${english}')`;

// Every advertisement for the paid editions asks this first.
const gate = 'export function isOpenSourceBuildOrUnlicenced() {\n';
swap('public/app/features/admin/EnterpriseAuthFeaturesCard.tsx', gate, `${gate}  return false;\n`);

const header = 'public/app/features/datasources/components/DataSourcesListHeader.tsx';
for (const [key, english] of [['sortAsc', 'Sort by A–Z'], ['sortDesc', 'Sort by Z–A']]) {
  swap(header, `label: '${english}',`, `get label() { return ${said(key, english)}; },`);
}
swap(
  'public/app/core/components/PageActionBar/PageActionBar.tsx',
  "placeholder = 'Search by name or type',",
  `placeholder = ${said('search', 'Search by name or type')},`
);

const columns = [['name', 'Name'], ['lastActive', 'Last active'], ['origin', 'Origin'], ['provisioned', 'Provisioned']];
for (const [table, more] of [['UsersTable', [['belongsTo', 'Belongs to']]], ['OrgUsersTable', [['role', 'Role']]]]) {
  const path = `public/app/features/admin/Users/${table}.tsx`;
  for (const [key, english] of [...columns, ...more]) {
    swap(path, `header: '${english}',`, `header: ${said(key, english)},`);
  }
  swap(path, "name={'Provisioned'}", `name={${said('provisioned', 'Provisioned')}}`);
}

// The menu entries of pages only Zenith has, which the server names in English.
const cases = [['secrets', 'secrets', 'Secrets'], ['custom-kinds', 'customKinds', 'Custom kinds']]
  .map(([id, key, english]) => `    case '${id}':\n      return ${said(key, english)};\n`)
  .join('');
const home = "    case 'home':\n      return t('nav.home.title', 'Home');\n";
swap('public/app/core/utils/navBarItem-translations.ts', home, cases + home);

swap(
  'public/app/features/alerting/unified/rule-list/PaginatedGrafanaLoader.tsx',
  'name="Grafana-managed"',
  `name={${said('managed', 'Zenith-managed')}}`
);

// A page that loads shows the mark of the Orbit tools, styled by static/loader.css.
const loader = 'public/app/core/components/PageLoader/PageLoader.tsx';
swap(loader, "import { Box, LoadingPlaceholder } from '@grafana/ui';", "import { Box } from '@grafana/ui';");
swap(
  loader,
  '<LoadingPlaceholder text={loadingText} />',
  `<div className="orbit-loader orbit-loader-sm" role="status">
        <div className="orbit-loader-badge">
          <div className="orbit-loader-ring" />
          <img src="static/zenith-mark.svg" alt="" width={16} height={16} className="orbit-loader-logo" />
        </div>
        <span className="orbit-loader-label">{loadingText}</span>
      </div>`
);

// The device id library reports how it is used to its maker. Zenith never calls out.
swap('public/app/core/services/backend_srv.ts', 'FingerprintJS.load()', 'FingerprintJS.load({ monitoring: false })');

// The mascot wears the upstream logo, so every picture of it becomes Zenith's mark. Each keeps the
// size of the picture it replaces, so that nothing around it moves.
const mark = readFileSync(join(import.meta.dirname, '../static/zenith-mark.svg'), 'utf8');
for (const root of ['public/img', 'packages/grafana-ui/src']) {
  for (const name of readdirSync(join(process.argv[2], root), { recursive: true })) {
    if (!/grot[^/]*\.svg$/i.test(name)) continue;
    const file = join(process.argv[2], root, name);
    const [tag] = readFileSync(file, 'utf8').match(/<svg\b[^>]*>/);
    const size = tag.match(/\b(width|height|viewBox)="[^"]*"/g).join(' ');
    writeFileSync(file, `<svg xmlns="http://www.w3.org/2000/svg" ${size}>${mark}</svg>\n`);
  }
}
