// Purpose: Fails the web build when a language Zenith offers has no translation chunk.
// Caller: .github/workflows/web.yml. Usage: node web/check-locales.mjs <frontend directory>
import fs from 'node:fs';

const build = `${process.argv[2]}/build`;
const files = fs.readdirSync(build).filter((name) => name.endsWith('.js'));
const app = files.filter((name) => name.startsWith('app.')).map((name) => fs.readFileSync(`${build}/${name}`, 'utf8')).join('');
// The same list as LANGUAGES in src/boot.rs.
const source = fs.readFileSync(new URL('../src/boot.rs', import.meta.url), 'utf8');
const list = source.match(/const LANGUAGES: \[&str; \d+\] = \[([^\]]+)\]/)[1];
const codes = [...list.matchAll(/"([^"]+)"/g)].map((found) => found[1]);
const missing = codes.filter((code) => {
  const chunk = app.match(new RegExp(`"\\./${code}/grafana\\.json":\\["\\d+",\\[(\\d+)\\]\\]`));
  return !chunk || !files.some((name) => name.startsWith(`${chunk[1]}.`));
});
if (!codes.length || missing.length) {
  console.error(`No translation chunk for: ${missing.join(', ') || 'an empty list'}`);
  process.exit(1);
}
console.log(`${codes.length} languages have their translation chunk`);
