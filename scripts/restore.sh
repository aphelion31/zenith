#!/bin/sh
# Purpose: Put a backup made by backup.sh into an empty database and empty folders.
# Caller: Operators, `sh scripts/restore.sh <directory>` with the environment of the new server.
# Dependencies: psql and pg_restore, tar.
# Main functions: Refuse a database or folder that holds something, restore, unpack.
# Side effects: Fills the database named by ZENITH_DATABASE_URL and the two folders.
set -eu

from=${1:?usage: restore.sh <directory>}
: "${ZENITH_DATABASE_URL:?set ZENITH_DATABASE_URL}"
[ -f "$from/database.dump" ] || { echo "$from holds no database.dump" >&2; exit 2; }

tables=$(psql -At -c "SELECT count(*) FROM pg_tables WHERE schemaname NOT IN ('pg_catalog', 'information_schema')" "$ZENITH_DATABASE_URL")
[ "$tables" = 0 ] || { echo "the database is not empty, nothing was changed" >&2; exit 3; }

check() {
  [ -f "$from/$1.tar" ] || return 0
  [ -n "$2" ] || { echo "the backup has $1, say where with $3" >&2; exit 2; }
  if [ -d "$2" ] && [ -n "$(ls -A "$2")" ]; then echo "$2 is not empty, nothing was changed" >&2; exit 3; fi
}
check provisioning "${ZENITH_PATHS_PROVISIONING:-}" ZENITH_PATHS_PROVISIONING
check images "${ZENITH_EXTERNAL_IMAGE_STORAGE_LOCAL_PATH:-}" ZENITH_EXTERNAL_IMAGE_STORAGE_LOCAL_PATH

pg_restore --no-owner --exit-on-error --single-transaction --dbname="$ZENITH_DATABASE_URL" "$from/database.dump"

unpack() {
  [ -f "$from/$1.tar" ] || return 0
  mkdir -p "$2"
  tar -C "$2" -xf "$from/$1.tar"
}
unpack provisioning "${ZENITH_PATHS_PROVISIONING:-}"
unpack images "${ZENITH_EXTERNAL_IMAGE_STORAGE_LOCAL_PATH:-}"
echo "restored from $from, now set the variables of secrets-to-keep.txt and settings.env"
