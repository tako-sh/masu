#!/usr/bin/env bash
# Run after timing. Use the same static HTTP probe and BusyBox images.
set -euo pipefail
probe=localhost/masu-probe:test
client=localhost/masu-build:test
port=18085
id=$(masu run -d --name isolated -p "$port:8080" "$probe" /probe private)
ip=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["state"]["ip"])' \
    "$XDG_RUNTIME_DIR/masu-oci/networks/$id/lease.json")
# A client in another standalone namespace must not reach the private address.
if result=$(masu run --rm "$client" /bin/busybox wget -T 2 -qO- "http://$ip:8080" 2>&1); then
    echo 'unexpected cross-container connection' >&2
    exit 1
fi
grep -q 'timed out' <<<"$result" || { echo "$result" >&2; exit 1; }
# Restore the same listener and namespace after replacing only the supervisor.
systemctl --user restart masu-runtime.service
test "$(curl -fsS --max-time 5 "http://127.0.0.1:$port/")" = private
masu stop -t 1 isolated
masu rm isolated
# A released host port must be reusable immediately.
masu run -d --name replacement -p "$port:8080" "$probe" /probe replacement
test "$(curl -fsS --max-time 5 "http://127.0.0.1:$port/")" = replacement
masu stop -t 1 replacement
masu rm replacement
masu run --rm "$client" /bin/busybox nslookup example.com 10.0.2.3
