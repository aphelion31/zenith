#!/bin/sh
# Purpose: Open the Zenith of a commit in a browser without compiling anything.
# Caller: Developers and agents, `sh scripts/preview.sh [git-ref]`, ended with Ctrl-C.
# Dependencies: git, gh, python3, openssl, ssh access to the VPS, Docker there.
# Main functions: Load the image CI built for the commit, run it next to a throwaway PostgreSQL, tunnel to it and
#   start a local proxy that signs the Orbit SSO ticket and adds sample data.
# Side effects: Containers, a network and an image named zenith-preview-* on the VPS, all removed on exit and at the
#   latest after four hours. Log in ~/deploy-logs. Listens on 127.0.0.1 here.
set -eu

ref=${1:-HEAD}
host=${ZENITH_VPS_HOST:-vps-circleit}
port=${ZENITH_PREVIEW_PORT:-3300}
role=${ZENITH_PREVIEW_ROLE:-superadmin}
case "$port" in ''|*[!0-9]*) echo 'ZENITH_PREVIEW_PORT must be a number' >&2; exit 2 ;; esac
cd "$(git rev-parse --show-toplevel)"
sha=$(git rev-parse "$ref^{commit}")
name=zenith-preview-$(git rev-parse --short "$sha")-$$
run() { ssh -o ControlMaster=no -o ControlPath=none -o BatchMode=yes "$host" "$@"; }

tmp=$(mktemp -d)
tunnel=''
cleanup() {
  trap - EXIT INT TERM HUP
  [ -z "$tunnel" ] || kill "$tunnel" 2>/dev/null || true
  # The bracket keeps pkill from matching the shell that runs it.
  run "pkill -f '[s]leep 14400; docker rm -f $name '; docker rm -f $name $name-db; docker network rm $name; docker rmi $name:image" >/dev/null 2>&1 || true
  rm -rf "$tmp"
}
trap cleanup EXIT
trap 'exit 130' INT TERM HUP

found=no
for id in $(gh run list --workflow ci.yml --commit "$sha" --limit 5 --json databaseId --jq '.[].databaseId'); do
  if gh run download "$id" --name zenith-image --dir "$tmp" 2>/dev/null; then found=yes; break; fi
done
[ "$found" = yes ] || { echo "CI keeps no image for $sha (yet), start one with: gh workflow run ci.yml --ref <branch>" >&2; exit 3; }
echo "sending the image to $host"
gzip -c "$tmp/zenith.tar" | run 'gunzip | docker load' >/dev/null

secret=$(openssl rand -hex 32)
# The secrets reach the server on stdin, so they show in no process list there.
remote_port=$(run sh -s <<REMOTE
set -eu
mkdir -p "\$HOME/deploy-logs"
exec 3>&1 >"\$HOME/deploy-logs/$name.log" 2>&1
docker tag zenith:ci $name:image
docker rmi zenith:ci
docker network create $name
export POSTGRES_PASSWORD=$(openssl rand -hex 24)
docker run -d --name $name-db --network $name --memory 1g --cpus 1 --tmpfs /var/lib/postgresql/data -e POSTGRES_PASSWORD postgres:17-alpine
until docker exec $name-db pg_isready -U postgres -h 127.0.0.1; do sleep 1; done
export ZENITH_SSO_SECRET=$secret
export ZENITH_SECRET_KEY=$(openssl rand -hex 32)
export ZENITH_DATABASE_URL="postgres://postgres:\$POSTGRES_PASSWORD@$name-db:5432/postgres"
docker run -d --name $name --network $name --memory 512m --cpus 1 -p 127.0.0.1::3000 \
  -e ZENITH_SSO_SECRET -e ZENITH_SECRET_KEY -e ZENITH_DATABASE_URL $name:image
nohup sh -c 'sleep 14400; docker rm -f $name $name-db; docker network rm $name; docker rmi $name:image' >/dev/null 2>&1 3>&- &
docker port $name 3000/tcp | head -1 | sed 's/.*://' >&3
REMOTE
)
case "$remote_port" in ''|*[!0-9]*) echo "the preview did not start, see ~/deploy-logs/$name.log on $host" >&2; exit 4 ;; esac

upstream=$((port + 1))
ssh -o ControlMaster=no -o ControlPath=none -o BatchMode=yes -o ExitOnForwardFailure=yes \
  -N -L "127.0.0.1:$upstream:127.0.0.1:$remote_port" "$host" &
tunnel=$!
ZENITH_SSO_SECRET=$secret python3 scripts/preview-proxy.py "$port" "$upstream" "$role"
