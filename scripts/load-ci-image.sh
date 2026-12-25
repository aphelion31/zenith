#!/bin/sh
# Purpose: Put the image a CI run kept into the Docker of a server, as zenith:ci.
# Caller: scripts/deploy-vps.sh, scripts/preview.sh, `sh scripts/load-ci-image.sh <run id> <ssh host>`.
# Dependencies: gh, curl and ssh here; curl, python3 and Docker on the server.
# Main functions: Ask GitHub for the signed address of the artifact, which is good for minutes, and let the server
#   fetch it. The image never passes through this machine.
# Side effects: Tags zenith:ci on the server. Exit 3 when the run keeps no image.
set -eu

run_id=$1 host=$2
repo=$(gh repo view --json nameWithOwner --jq .nameWithOwner)
artifact=$(gh api "repos/$repo/actions/runs/$run_id/artifacts?name=zenith-image" \
  --jq '[.artifacts[] | select(.expired | not)][0].id // empty')
[ -n "$artifact" ] || exit 3
# The token and the address go in on stdin, so they show in no process list.
url=$(printf 'header = "Authorization: Bearer %s"\n' "$(gh auth token)" |
  curl -fsS -K - -o /dev/null -w '%{redirect_url}' "https://api.github.com/repos/$repo/actions/artifacts/$artifact/zip")
[ -n "$url" ] || { echo 'GitHub gave no address for the image' >&2; exit 4; }
printf 'url = "%s"\n' "$url" | ssh -o ControlMaster=no -o ControlPath=none -o BatchMode=yes "$host" '
  set -eu
  zip=$(mktemp); trap "rm -f $zip" EXIT
  curl -fsS --retry 3 -K - -o "$zip"
  python3 -c "import shutil, sys, zipfile
shutil.copyfileobj(zipfile.ZipFile(sys.argv[1]).open(\"zenith.tar\"), sys.stdout.buffer)" "$zip" | docker load >/dev/null'
