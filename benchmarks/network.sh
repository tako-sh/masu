#!/usr/bin/env bash
# Run after timing. Use the same static HTTP probe and BusyBox images.
set -euo pipefail
probe=localhost/masu-probe:test
client=localhost/masu-build:test
# Exercise both sides of the worker pool under contention. Reuse the
# names immediately and check that each job receives only its own output.
python3 - "$client" <<'PY'
from concurrent.futures import ThreadPoolExecutor
import subprocess, sys

def job(i):
    result = subprocess.run([
        "masu", "run", "--rm", "--name", f"short-{i}", sys.argv[1],
        "/bin/busybox", "sh", "-c", 'printf "out-$1"; printf "err-$1" >&2; exit "$1"', "job", str(i),
    ], capture_output=True, timeout=30)
    assert result.returncode == i, result
    assert result.stdout == f"out-{i}".encode(), result
    assert result.stderr == f"err-{i}".encode(), result

with ThreadPoolExecutor(max_workers=8) as pool:
    for _ in range(2):
        list(pool.map(job, range(1, 9)))
PY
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

# A diagnostic process can pin the old namespace past rm. Its uplink must
# already be down. The kernel should reclaim it after the last user leaves.
owner=$(cat "$XDG_RUNTIME_DIR/masu-oci/owner.pid")
links() { sudo -n nsenter --target "$owner" --net ip -j link show type veth; }
masu run -d --name pinned "$probe" /probe hold
pid=$(masu inspect pinned | python3 -c 'import json,sys; print(json.load(sys.stdin)["pid"])')
coproc PIN { sudo -n nsenter --target "$pid" --net /bin/sh -c 'echo ready; read -r release'; }
read -r ready <&"${PIN[0]}"
test "$ready" = ready
masu stop -t 1 pinned
masu rm pinned
links | python3 -c 'import json,sys; peers=[v for v in json.load(sys.stdin) if v["ifname"].startswith("msv")]; assert peers and all("UP" not in p["flags"] for p in peers), peers'
pin_pid=$PIN_PID
echo release >&"${PIN[1]}"
wait "$pin_pid"
for _ in {1..100}; do
    remaining=$(links)
    if [[ $remaining != *msv* ]]; then exit 0; fi
    sleep .05
done
echo "Orphaned standalone links: $remaining" >&2
exit 1
