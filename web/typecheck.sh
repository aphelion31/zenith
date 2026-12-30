#!/usr/bin/env bash
# Purpose: Type check our pages against upstream's types, which the bundler does not.
# Caller: .github/workflows/web.yml, after web/build.sh.
# Dependencies: the source and node_modules build.sh left in <work>/src.
# Side effects: writes <work>/src/tsconfig.zenith.json.
set -euo pipefail

cd "${1:?usage: web/typecheck.sh <work directory>}/src"
cat > tsconfig.zenith.json <<'JSON'
{
  "extends": "./tsconfig.json",
  "compilerOptions": { "incremental": false },
  "include": [
    "public/app/zenith/**/*.ts*",
    "public/app/types/**/*.d.ts",
    "public/app/**/*.d.ts",
    "packages/grafana-data/typings",
    "packages/grafana-ui/src/types"
  ]
}
JSON
status=0
pnpm exec tsc --noEmit -p tsconfig.zenith.json > tsc.log || status=$?
# Upstream's own files are not ours to judge. A failure that names no file is one of the set-up.
if grep -E '^(public/app/zenith/|error )' tsc.log; then
  exit 1
fi
if [ "$status" -ne 0 ] && ! grep -q 'error TS' tsc.log; then
  cat tsc.log
  exit "$status"
fi
echo "Our files type check"
