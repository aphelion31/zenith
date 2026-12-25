// Purpose: Put Zenith's name where the interface's texts name the running product. Names of other
// Grafana products and of the company stay, and so do keys.
// Caller: web/build.sh <upstream source>. Dependencies: Node.
// Side effects: Rewrites public/locales/*/grafana.json of the fetched source.
import { existsSync, readFileSync, readdirSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';

const locales = join(process.argv[2], 'public/locales');
const product = /\bGrafana\b(?![ -](Cloud|Labs|Enterprise|OnCall|Incident|IRM|SIFT|Assistant|Play|Alloy|Agent|Faro|Pro)\b)/g;
const named = (value) => {
  if (typeof value === 'string') return value.replace(product, 'Zenith');
  return Object.fromEntries(Object.entries(value).map(([key, inner]) => [key, named(inner)]));
};
for (const locale of readdirSync(locales)) {
  const file = join(locales, locale, 'grafana.json');
  // Some folders there hold texts of editions this build does not carry.
  if (!existsSync(file)) continue;
  writeFileSync(file, `${JSON.stringify(named(JSON.parse(readFileSync(file, 'utf8'))), null, 2)}\n`);
}
