// Purpose: Lay a .br and a .gz beside every text file of the built frontend, so the server never
// compresses them at run time. Prints what the first page load weighs.
// Caller: web/build.sh <frontend folder>. Dependencies: Node's zlib.
// Side effects: Writes the .br and .gz files.
import { existsSync, readFileSync, readdirSync, statSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { brotliCompressSync, constants, gzipSync } from 'node:zlib';

const root = process.argv[2];
for (const name of readdirSync(root, { recursive: true })) {
  const file = join(root, name);
  if (!/\.(js|css|json|svg|html|txt|wasm|ttf)$/.test(name) || !statSync(file).isFile()) continue;
  const plain = readFileSync(file);
  if (plain.length < 1024) continue;
  writeFileSync(`${file}.br`, brotliCompressSync(plain, { params: { [constants.BROTLI_PARAM_SIZE_HINT]: plain.length } }));
  writeFileSync(`${file}.gz`, gzipSync(plain, { level: 9 }));
}

const { entrypoints } = JSON.parse(readFileSync(join(root, 'build/assets-manifest.json'), 'utf8'));
const first = new Set(['app', 'dark'].flatMap((e) => [...entrypoints[e].assets.js, ...entrypoints[e].assets.css]));
// Small files have no packed copy and travel as they are.
const sent = (file, suffix) => statSync(existsSync(file + suffix) ? file + suffix : file).size;
const weigh = (suffix) => [...first].reduce((sum, path) => sum + sent(join(root, path.replace(/^public\//, '')), suffix), 0);
for (const [label, suffix] of [['plain', ''], ['gzip', '.gz'], ['brotli', '.br']]) {
  console.log(`first page load ${label}: ${(weigh(suffix) / 1e6).toFixed(2)} MB in ${first.size} files`);
}
