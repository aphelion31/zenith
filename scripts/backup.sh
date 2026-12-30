#!/bin/sh
# Purpose: Save the database, the provisioning folder, the stored images and the settings.
# Caller: Operators, `sh scripts/backup.sh <new-directory>` with the environment of the server.
# Dependencies: pg_dump of the database's major version or newer, tar.
# Main functions: Dump, archive the two folders, list the settings without any secret.
# Side effects: Creates the directory and writes into it. Changes nothing else.
set -eu
umask 077

out=${1:?usage: backup.sh <new-directory>}
: "${ZENITH_DATABASE_URL:?set ZENITH_DATABASE_URL}"
mkdir "$out"

pg_dump --format=custom --no-owner --file="$out/database.dump" "$ZENITH_DATABASE_URL"

save() {
  if [ -n "$2" ] && [ -d "$2" ]; then tar -C "$2" -cf "$out/$1.tar" .; fi
}
save provisioning "${ZENITH_PATHS_PROVISIONING:-}"
save images "${ZENITH_EXTERNAL_IMAGE_STORAGE_LOCAL_PATH:-}"

# Secrets and addresses that can hold a password are only named: keep them somewhere safe.
# A value with a user name in an address counts too.
hidden='^[A-Z0-9_]*(SECRET|PASSWORD|KEY|TOKEN|DATABASE_URL)[A-Z0-9_]*=|://[^[:space:]]*@'
env | grep '^ZENITH_' | grep -Ev "$hidden" | sort >"$out/settings.env" || true
env | grep '^ZENITH_' | grep -E "$hidden" | cut -d= -f1 | sort >"$out/secrets-to-keep.txt" || true
echo "saved to $out"
