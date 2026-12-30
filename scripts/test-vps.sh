#!/bin/sh
# Purpose: Run format, clippy and tests for a git ref on the VPS, inside Docker, never on the Mac.
# Caller: Developers and agents, `sh scripts/test-vps.sh [git-ref]`.
# Dependencies: git, ssh access to the VPS, Docker on the VPS.
# Main functions: Ship a source archive, guard on free memory, run cargo in a capped container next to throwaway databases.
# Side effects: Log in ~/deploy-logs, image zenith-ci and zenith-cargo-* cache volumes on the VPS.
set -eu

ref=${1:-HEAD}
host=${ZENITH_VPS_HOST:-vps-circleit}
cd "$(git rev-parse --show-toplevel)"
rev=$(git rev-parse --short "$ref")
run() { ssh -o ControlMaster=no -o ControlPath=none -o BatchMode=yes "$host" "$@"; }

src=$(run 'mkdir -p "$HOME/.cache" "$HOME/deploy-logs" && mktemp -d "$HOME/.cache/zenith-test.XXXXXX"')
case "$src" in */.cache/zenith-test.*) ;; *) echo "unexpected remote path" >&2; exit 2 ;; esac
trap 'run "rm -r -- $src"' EXIT
git archive --format=tar.gz "$ref" | run "tar -xzf - -C $src"

run sh -s -- "$rev" "$src" <<'REMOTE'
set -eu
rev=$1 src=$2 log=$HOME/deploy-logs/zenith-test-$1.log
free_mb=$(awk '/^MemAvailable:/ {print int($2 / 1024)}' /proc/meminfo)
[ "$free_mb" -ge 4000 ] || { echo "only ${free_mb} MB available, need 4000 MB" >&2; exit 3; }
# Toolchain image, so rustfmt, clippy and musl-dev are not installed again on every run.
printf 'FROM rust:1-alpine\nRUN apk add --no-cache musl-dev && rustup component add rustfmt clippy\n' \
  | docker build -q -t zenith-ci - >"$log" 2>&1 || { tail -20 "$log"; exit 5; }
# Throwaway PostgreSQL in memory on a private network. sqlx gives every test its own database.
net=zenith-test-$rev-$$
trap 'docker stop "$net" "$net-mysql" >/dev/null 2>&1 || true; docker network rm "$net" >/dev/null 2>&1 || true' EXIT
docker network create "$net" >/dev/null
docker run -d --rm --name "$net" --network "$net" --network-alias db --cpus 1 --memory 512m \
  --tmpfs /var/lib/postgresql/data -e POSTGRES_PASSWORD=zenith postgres:17-alpine >/dev/null
docker run -d --rm --name "$net-mysql" --network "$net" --network-alias mysql --cpus 1 --memory 768m \
  --tmpfs /var/lib/mysql -e MYSQL_ROOT_PASSWORD=zenith -e MYSQL_DATABASE=zenith mysql:8.4 >/dev/null
i=0
until docker exec "$net-mysql" mysqladmin ping -h 127.0.0.1 -pzenith >/dev/null 2>&1; do
  i=$((i + 1)); [ "$i" -lt 90 ] || { echo "test MySQL did not start" >&2; exit 6; }
  sleep 1
done
i=0
until docker exec "$net" pg_isready -q -h 127.0.0.1 -U postgres; do
  i=$((i + 1)); [ "$i" -lt 60 ] || { echo "test database did not start" >&2; exit 6; }
  sleep 1
done
# Low CPU weight and two cores at most, so production containers always win.
status=0
docker run --rm --cpus 2 --cpu-shares 128 --memory 3g -e CARGO_BUILD_JOBS=2 \
  --network "$net" -e DATABASE_URL=postgres://postgres:zenith@db:5432/postgres \
  -e ZENITH_TEST_MYSQL_URL=mysql://root:zenith@mysql:3306/zenith \
  -v "$src:/app:ro" -v zenith-cargo-registry:/usr/local/cargo/registry -v zenith-cargo-target:/target \
  -e CARGO_TARGET_DIR=/target -w /app zenith-ci sh -c '
    set -e
    cargo fmt --all --check
    cargo clippy --all-targets --locked -- -D warnings
    cargo test --locked' >>"$log" 2>&1 || status=$?
grep -E '^(error|warning|test |test result)|panicked' "$log" | tail -40 || true
echo "exit $status, log $log"
exit "$status"
REMOTE
