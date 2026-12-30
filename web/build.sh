#!/usr/bin/env bash
# Purpose: Build the frontend: fetch the pinned upstream source, lay Zenith's files and patches
# over it, and build it with upstream's own script.
# Caller: .github/workflows/web.yml, the image build. Never on the Mac.
# Dependencies: git, curl, unzip, rsvg-convert, Node as upstream's .nvmrc asks, network.
# Side effects: Writes <work>/src and <work>/frontend.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
work="${1:?usage: web/build.sh <work directory>}"
# shellcheck source=upstream.env
. "$here/upstream.env"

src="$work/src"
rm -rf "$src" "$work/frontend"
git init -q "$src"
git -C "$src" fetch -q --depth 1 "$REPO" "$COMMIT"
git -C "$src" checkout -q FETCH_HEAD
mkdir -p "$src/public/app/zenith"
cp -R "$here/src/." "$src/public/app/zenith/"
git -C "$src" apply --verbose "$here"/patches/*.patch
# The Indonesian of our own pages, English being written where each text is used.
node -e '
const fs = require("fs");
const [ours, theirs, more] = process.argv.slice(1).map((file) => JSON.parse(fs.readFileSync(file, "utf8")));
fs.writeFileSync(process.argv[2], JSON.stringify({ ...theirs, ...ours, ...more }, null, 2) + "\n");
' "$here/locales/id-ID.json" "$src/public/locales/id-ID/grafana.json" "$here/locales/id-ID-upstream.json"
# Zenith's mark wherever the interface draws the product's.
for icon in grafana_icon grafana_mask_icon grafana_mask_icon_white icons/mono/grafana; do
  cp "$here/../static/zenith-mark.svg" "$src/public/img/$icon.svg"
done
rsvg-convert -w 32 -h 32 "$here/../static/zenith-mark.svg" -o "$src/public/img/fav32.png"
rsvg-convert -w 180 -h 180 "$here/../static/zenith-mark.svg" -o "$src/public/img/apple-touch-icon.png"

node "$here/brand.mjs" "$src"

cd "$src"
manager="$(node -p "require('./package.json').packageManager.split('+')[0]")"
npm install -g "$manager"
# The patches change one dependency, so the lock file may move by that much.
pnpm install --no-frozen-lockfile
NO_SOURCEMAP=1 bash scripts/build-frontend.sh build
mv dist/frontend "$work/frontend"
cp LICENSE NOTICE.md "$work/frontend/"
# Source maps are not served to anyone.
find "$work/frontend" -name '*.map' -delete

# The data sources that live in repositories of their own, as their browser files only.
grep -v '^#' "$here/plugins.tsv" | while read -r id version sum; do
  curl -fsSL --retry 5 -o "$work/plugin.zip" \
    "https://grafana.com/api/plugins/$id/versions/$version/download?os=linux&arch=amd64"
  echo "$sum  $work/plugin.zip" | sha256sum -c -
  rm -rf "$work/plugin"
  unzip -q "$work/plugin.zip" -d "$work/plugin"
  dest="$work/frontend/app/plugins/datasource/$id"
  mkdir -p "$dest"
  mv "$work/plugin/$id" "$dest/dist"
  # Their server programs and source maps have no use here.
  find "$dest" \( -name 'gpx_*' -o -name '*.map' -o -name go_plugin_build_manifest \) -delete
  test -s "$dest/dist/module.js"
done
rm -rf "$work/plugin" "$work/plugin.zip"

# Keep metadata from the same pinned sources as the frontend and plugin bundles.
node - "$src" "$work/frontend" <<'NODE'
const fs = require('fs');
const path = require('path');
const [src, frontend] = process.argv.slice(2);
const plugins = new Map();
for (const root of [path.join(src, 'public/app/plugins/panel'), path.join(src, 'public/app/plugins/datasource'), path.join(frontend, 'app/plugins/datasource')]) {
  for (const name of fs.readdirSync(root)) {
    for (const file of [path.join(root, name, 'plugin.json'), path.join(root, name, 'dist/plugin.json')]) {
      if (!fs.existsSync(file)) continue;
      const plugin = JSON.parse(fs.readFileSync(file, 'utf8'));
      if (!plugin.id || !['panel', 'datasource'].includes(plugin.type)) continue;
      if (plugin.type === 'datasource') {
        // Where the browser loads it from: its own built files, or else the main bundle.
        const own = fs.existsSync(path.join(frontend, 'app/plugins/datasource', plugin.id, 'dist/module.js'));
        plugin.baseUrl = `public/app/plugins/datasource/${own ? `${plugin.id}/dist` : name}`;
        plugin.module = own ? `${plugin.baseUrl}/module.js` : `core:plugin/${name}`;
        // As a script tag: the other way evaluates the file, which the page's policy forbids. The
        // frontend only looks the strategy up for a plugin that names a version.
        plugin.loadingStrategy = 'script';
        if (!plugin.info.version || plugin.info.version.startsWith('%')) plugin.info.version = require(path.join(src, 'package.json')).version;
      } else {
        plugin.baseUrl = `public/app/plugins/panel/${name}`;
      }
      // A logo is named relative to its plugin.
      for (const [size, logo] of Object.entries(plugin.info?.logos ?? {})) {
        if (logo) plugin.info.logos[size] = `${plugin.baseUrl}/${logo}`;
      }
      plugins.set(plugin.id, plugin);
    }
  }
}
if (!plugins.size) throw new Error('No plugin metadata found');
fs.writeFileSync(path.join(frontend, 'plugin-metadata.json'), JSON.stringify([...plugins.values()]));
NODE

node "$here/compress.mjs" "$work/frontend"
