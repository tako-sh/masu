#!/usr/bin/env bash
# Requires the installed Linux runtime, named bridge DNS and Docker Hub access.
set -euo pipefail
umask 077
image=$(roka pull postgres:16-alpine)
[[ $image =~ ^sha256:[0-9a-f]{64}$ ]]
suffix=$(openssl rand -hex 6)
name="postgres-$suffix"
network="private-$suffix"
volume="records-$suffix"
work=$(mktemp -d)
cleanup() {
    if [[ $? != 0 ]]; then
        roka logs --tail 30 "$name" >&2 || true
        roka stop -t 5 "$name" || true
        roka rm "$name" || true
        roka volume rm "$volume" || true
    fi
    rm -rf "$work"
}
trap cleanup EXIT
password=$(openssl rand -hex 24)
printf 'POSTGRES_PASSWORD=%s\n' "$password" >"$work/server.env"
printf 'PGHOST=records\nPGUSER=postgres\nPGDATABASE=postgres\nPGCONNECT_TIMEOUT=3\nPGPASSWORD=%s\n' \
    "$password" >"$work/client.env"
unset password

# Each invocation creates a new server and a separate client. Only the named
# volume survives, and only the client resolves the server's network alias.
query() {
    local result
    roka run -d --name "$name" --network "$network" --network-alias records \
        --env-file "$work/server.env" -v "$volume:/var/lib/postgresql/data" "$image"
    # Expand positional parameters only in the client shell.
    # shellcheck disable=SC2016
    result=$(timeout -k 5s 60s roka run --rm --network "$network" \
        --env-file "$work/client.env" "$image" sh -ec '
        for attempt in $(seq 1 25); do
            if pg_isready -q -t 1; then
                exec psql -XwqAt -v ON_ERROR_STOP=1 -c "$1"
            fi
            sleep 1
        done
        echo "PostgreSQL did not become ready" >&2
        exit 1
    ' query "$1")
    test "$result" = "$suffix"
    roka stop -t 20 "$name"
    roka inspect "$name" | jq -e '.running == false and .exit_code == 0' >/dev/null
    roka rm "$name"
}

query "CREATE TABLE records (value text); INSERT INTO records VALUES ('$suffix') RETURNING value"
roka volume ls | grep -Fxq "$volume"
query "SELECT value FROM records"
roka volume rm "$volume"
echo "PostgreSQL 16 preserved the record across container recreation"
