#!/usr/bin/env bash
# Use the release archive installed by benchmarks/setup.sh on a fresh runner.
set -euo pipefail
[[ $GITHUB_ACTIONS = true && $RUNNER_ENVIRONMENT = github-hosted ]]
masu doctor
work=$(mktemp -d)
probe=localhost/masu-probe:test
client=localhost/masu-build:test
mkdir "$work/probe" "$work/client"
gcc -Os -static -s -o "$work/probe/probe" benchmarks/probe.c
printf 'FROM scratch\nCOPY probe /probe\nCMD ["/probe"]\n' > "$work/probe/Dockerfile"
cp "$(command -v busybox)" "$work/client/busybox"
printf 'FROM scratch\nCOPY busybox /bin/busybox\n' > "$work/client/Dockerfile"
masu build "$work/probe" -t "$probe"
masu build "$work/client" -t "$client"
masu run --rm "$probe" | grep -Eq '^[0-9]+$'

# Verify a cached export and repair a same-size corrupted public layer.
layout="$work/oci"
export_image() {
    masu build "$work/client" --oci "$layout" "$@"
}
config=$(export_image)
manifest=$(jq -er '.manifests[0].digest' "$layout/index.json")
blobs="$layout/blobs/sha256"
layer=$(jq -er '.layers[0].digest' "$blobs/${manifest#sha256:}")
file="$blobs/${layer#sha256:}"
size=$(stat -c %s "$file")
truncate -s 0 "$file"
truncate -s "$size" "$file"
test "$(export_image)" = "$config"
for digest in "$manifest" "$config" "$layer"; do
    hash=${digest#sha256:}
    printf '%s  %s\n' "$hash" "$blobs/$hash" | sha256sum -c -
done
touch -r "$work/client/busybox" "$work/stamp"
printf 'edited' | dd of="$work/client/busybox" conv=notrunc status=none
touch -r "$work/stamp" "$work/client/busybox"
edited=$(export_image)
test "$edited" != "$config"
test "$(export_image --no-cache)" = "$edited"

# Guarded removal cannot stop a live process or make its name available.
masu run -d --name held "$probe" /probe hold
if masu rm held 2>"$work/error"; then exit 1; fi
grep -q 'stop the container' "$work/error"
masu exec held /probe | grep -Eq '^[0-9]+$'
masu stop -t 1 held
masu start held
masu exec held /probe | grep -Eq '^[0-9]+$'
masu stop -t 1 held
masu rm held

# This test requires a clean network inventory to detect orphaned links.
bash benchmarks/network.sh

# Kill the client while the app is live. Recovery must retain auto-removal
# even when Stop cancels the normal restart monitor.
masu run --rm --name abandoned "$probe" /probe hold &
cli=$!
for _ in {1..100}; do
    if masu inspect abandoned > "$work/inspect" 2>/dev/null && jq -e '.running' "$work/inspect"; then break; fi
    sleep .1
done
id=$(jq -er 'select(.running) | .id' "$work/inspect")
kill -KILL "$cli"
wait "$cli" || test "$?" -eq 137
systemctl --user restart masu-runtime.service
masu exec abandoned /probe | grep -Eq '^[0-9]+$'
masu stop -t 1 abandoned
if masu start abandoned 2>"$work/error"; then exit 1; fi
grep -q 'cannot restart an auto-remove container' "$work/error"

# Replace the supervisor again with the exited task awaiting collection.
systemctl --user restart masu-runtime.service
for _ in {1..90}; do
    if [[ ! -d "$XDG_RUNTIME_DIR/masu-oci/tasks/$id" ]]; then break; fi
    sleep 1
done
test ! -d "$XDG_RUNTIME_DIR/masu-oci/tasks/$id"
test ! -d "$HOME/.local/share/masu-runtime/logs/$id"
test ! -d "$HOME/.local/share/masu-runtime/writable/$id"
masu run --rm --name abandoned "$probe" | grep -Eq '^[0-9]+$'
