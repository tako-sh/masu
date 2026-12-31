#!/usr/bin/env bash
# Entrypoint inside a fresh Bencher microVM. Never install services on a host.
set -euo pipefail
cd /bench
[[ $EUID = 0 && -f /etc/bencher/config.json ]] || { echo 'Expected a Bencher guest' >&2; exit 1; }
[[ ${KIND:-} =~ ^(check|timing|roka|docker|podman)$ && ${REPLICA:-} =~ ^[123]$ ]]
[[ ${REVISION:-} =~ ^[a-f0-9]{40}$ && ${BATCH:-} =~ ^[0-9]+-[0-9]+$ ]]
[[ ${BENCH_SPEC:-} =~ ^[a-z0-9][a-z0-9-]{0,63}$ ]]
printf 'BENCH_SPEC=%s\n' "$BENCH_SPEC" >job.env
printf 'KIND=%s\nREPLICA=%s\nREVISION=%s\nBATCH=%s\n' "$KIND" "$REPLICA" "$REVISION" "$BATCH" >>job.env
# The Bencher init stays PID 1 outside this namespace and captures only BMF on stdout.
: > job.log
trap 'cat job.log >&2' EXIT
export container=bencher
unshare --mount --uts --ipc --net --pid --fork --kill-child --mount-proc \
    bash /bench/benchmarks/bencher/init.sh >>job.log 2>&1
test -s "$KIND-$REPLICA.json"
cat metrics.json
