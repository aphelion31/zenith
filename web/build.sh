#!/usr/bin/env bash
# Purpose: Build the frontend: fetch the pinned upstream source, lay Zenith's files and patches
# over it, and build it with upstream's own script.
# Caller: .github/workflows/web.yml, the image build. Never on the Mac.
# Dependencies: git, Node as upstream's .nvmrc asks, network.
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

cd "$src"
manager="$(node -p "require('./package.json').packageManager.split('+')[0]")"
npm install -g "$manager"
# The patches change one dependency, so the lock file may move by that much.
pnpm install --no-frozen-lockfile
NO_SOURCEMAP=1 bash scripts/build-frontend.sh build
mv dist/frontend "$work/frontend"
