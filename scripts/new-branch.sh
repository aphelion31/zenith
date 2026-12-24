#!/usr/bin/env bash
# Purpose: Cut a work branch from the latest origin/develop.
# Caller: Developers and agents starting new work.
# Dependencies: bash, git, gh (reads merged branch numbers), scripts/check-branch.sh.
# Main functions: Pick the next ZTH number, validate the name, switch to the new branch.
# Side effects: Fetches origin and creates a local branch.
#   scripts/new-branch.sh feat-alert-rules         -> ZTH-<next>/feat-alert-rules
#   scripts/new-branch.sh ZTH-002/fix-query-timeout    -> as given
set -euo pipefail
arg=${1:?usage: scripts/new-branch.sh <type>-<description> | ZTH-NNN/<type>-<description>}
if [[ -n "$(git status --porcelain)" ]]; then
  echo "✖ Working tree is not clean. Commit or stash first." >&2
  exit 1
fi
git fetch --prune origin
if [[ "$arg" == ZTH-* ]]; then
  name=$arg
else
  last=$({ git branch -a; gh pr list --state all --limit 500 --json headRefName --jq '.[].headRefName' 2>/dev/null || true; git log -n 200 --format=%s origin/develop 2>/dev/null || true; } | grep -oE 'ZTH-[0-9]+' | sed 's/ZTH-//' | sort -n | tail -1 || true)
  next=$(printf '%03d' $(( 10#${last:-0} + 1 )))
  name="ZTH-$next/$arg"
fi
"$(dirname "$0")/check-branch.sh" "$name"
git switch -c "$name" origin/develop
echo "✔ On $name (from origin/develop)"
