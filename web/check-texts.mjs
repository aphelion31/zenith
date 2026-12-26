// Purpose: Fails when a zenith.* text of our pages has no Indonesian, or a translation has no text.
// Caller: .github/workflows/web.yml.
// Dependencies: Node.
// Side effects: none.
import { readdirSync, readFileSync } from 'node:fs';
import { join } from 'node:path';

const here = import.meta.dirname;
const used = new Set();
for (const file of readdirSync(join(here, 'src'), { recursive: true })) {
  if (file.endsWith('.tsx') || file.endsWith('.ts')) {
    const source = readFileSync(join(here, 'src', file), 'utf8');
    for (const [, key] of source.matchAll(/\bt\(\s*'(zenith\.[\w.-]+)'/g)) {
      used.add(key);
    }
  }
}
const leaves = (tree, prefix) =>
  Object.entries(tree).flatMap(([name, value]) =>
    typeof value === 'string' ? [prefix + name] : leaves(value, `${prefix}${name}.`)
  );
const translated = new Set(leaves(JSON.parse(readFileSync(join(here, 'locales/id-ID.json'), 'utf8')), ''));
const missing = [...used].filter((key) => !translated.has(key));
const stale = [...translated].filter((key) => !used.has(key));
if (missing.length || stale.length) {
  console.error({ missing, stale });
  process.exit(1);
}
// The texts brand.mjs puts into upstream files.
const branded = [...readFileSync(join(here, 'brand.mjs'), 'utf8').matchAll(/(?:said\(|\['[\w-]+', )'(\w+)', '[A-Z]/g)];
const known = JSON.parse(readFileSync(join(here, 'locales/id-ID-upstream.json'), 'utf8')).zenithBrand;
const untranslated = branded.map(([, key]) => key).filter((key) => !known[key]);
if (!branded.length || untranslated.length) {
  console.error({ untranslated });
  process.exit(1);
}
console.log(`${used.size} texts, all in Indonesian`);
