#!/bin/sh
# Purpose: Put a Zenith image on the VPS and swap it into the running stack.
# Caller: Operators on a workstation, `sh scripts/deploy-vps.sh [git-ref]`.
# Dependencies: git, gh, ssh access to the VPS, Docker with BuildKit on the VPS.
# Main functions: Load the image CI built for that commit. Without one, or with ZENITH_BUILD_ON_VPS=1, ship the source, guard on free memory and build zenith:<rev> there (Cargo jobs capped, log in ~/deploy-logs). Dump the database, keep zenith:prev, recreate, health check.
# Side effects: Writes ~/backups/zenith-pre-<rev>-<time>.dump, retags zenith:latest on the VPS (previous image at zenith:prev) and recreates the zenith container.
set -eu

ref=${1:-HEAD}
host=${ZENITH_VPS_HOST:-vps-circleit}
min_free_mb=${ZENITH_BUILD_MIN_FREE_MB:-2000}
jobs=${ZENITH_CARGO_BUILD_JOBS:-2}
stack=${ZENITH_VPS_STACK:-/home/circleit/developments/config-docker/orchestrator/zenith}

case "$min_free_mb" in *[!0-9]*) echo 'ZENITH_BUILD_MIN_FREE_MB must be a number' >&2; exit 2 ;; esac
case "$jobs" in ''|*[!0-9]*) echo 'ZENITH_CARGO_BUILD_JOBS must be a number' >&2; exit 2 ;; esac
case "$stack" in /*) ;; *) echo 'ZENITH_VPS_STACK must be an absolute path' >&2; exit 2 ;; esac
case "$stack" in *[!A-Za-z0-9/._-]*) echo 'ZENITH_VPS_STACK has unsupported characters' >&2; exit 2 ;; esac

cd "$(git rev-parse --show-toplevel)"
rev=$(git rev-parse --short "$ref")
run() { ssh -o ControlMaster=no -o ControlPath=none -o BatchMode=yes "$host" "$@"; }

# The image of the last three days of pushes to develop and master is kept by CI.
loaded=no
if [ -z "${ZENITH_BUILD_ON_VPS:-}" ]; then
  run_id=$(gh run list --workflow ci.yml --event push --status success --commit "$(git rev-parse "$ref^{commit}")" \
    --limit 1 --json databaseId --jq '.[0].databaseId // empty')
  if [ -n "$run_id" ]; then
    tmp=$(mktemp -d)
    trap 'rm -rf "$tmp"' EXIT
    echo "sending the image of CI run $run_id to $host"
    gh run download "$run_id" --name zenith-image --dir "$tmp"
    gzip -c "$tmp/zenith.tar" | run 'gunzip | docker load' >/dev/null
    loaded=yes
  fi
fi

if [ "$loaded" = no ]; then
  echo "shipping the source of $rev to $host"
  git archive --format=tar.gz "$ref" | run 'rm -rf "$HOME/.cache/zenith-build/src" && mkdir -p "$HOME/.cache/zenith-build/src" && tar -xzf - -C "$HOME/.cache/zenith-build/src"'
fi

run sh -s -- "$rev" "$min_free_mb" "$stack" "$jobs" "$loaded" <<'REMOTE'
set -eu
rev=$1 min_free_mb=$2 stack=$3 jobs=$4 loaded=$5

if [ "$loaded" = yes ]; then
  docker tag zenith:ci "zenith:$rev"
  docker rmi zenith:ci >/dev/null
else
  free_mb=$(awk '/^MemAvailable:/ {print int($2 / 1024)}' /proc/meminfo)
  if [ "$free_mb" -lt "$min_free_mb" ]; then
    echo "only ${free_mb} MB of memory available, need ${min_free_mb} MB. Nothing was changed." >&2
    exit 3
  fi

  cd "$HOME/.cache/zenith-build/src"
  # Capped Cargo jobs so the build never starves the other stacks on the VPS.
  mkdir -p "$HOME/deploy-logs"
  DOCKER_BUILDKIT=1 docker build --build-arg CARGO_BUILD_JOBS="$jobs" --build-arg COMMIT="$rev" --tag "zenith:$rev" . >"$HOME/deploy-logs/zenith-build-$rev.log" 2>&1 \
    || { echo "build failed, see ~/deploy-logs/zenith-build-$rev.log" >&2; exit 5; }
fi
cd "$stack"
docker compose up --detach --no-recreate postgres >/dev/null 2>&1

# The new version changes the database when it starts, so without a dump nothing is swapped.
mkdir -p "$HOME/backups"
dump=$HOME/backups/zenith-pre-$rev-$(date +%Y%m%d-%H%M).dump
# This script arrives on standard input, which exec would swallow.
if ! (umask 077 && docker compose exec -T postgres sh -c 'pg_dump -Fc -U "$POSTGRES_USER" -d "$POSTGRES_DB"' </dev/null >"$dump"); then
  rm -f "$dump"
  echo 'The database could not be dumped. The running version was not changed.' >&2
  exit 6
fi
echo "dump $dump"

if docker image inspect zenith:latest >/dev/null 2>&1; then
  docker tag zenith:latest zenith:prev
fi
docker tag "zenith:$rev" zenith:latest
docker compose up --detach --force-recreate --no-deps zenith >/dev/null 2>&1
state=starting
i=0
while [ "$i" -lt 30 ]; do
  state=$(docker inspect zenith --format '{{.State.Health.Status}}' 2>/dev/null || echo missing)
  [ "$state" = healthy ] && break
  i=$((i + 1))
  sleep 2
done
echo "image zenith:$rev"
echo "health $state"
if [ "$state" != healthy ]; then
  docker logs --tail 5 zenith >&2 2>&1 || true
  echo 'Zenith did not become healthy. Restore with: docker tag zenith:prev zenith:latest && docker compose up -d --force-recreate --no-deps zenith' >&2
  exit 4
fi
REMOTE
