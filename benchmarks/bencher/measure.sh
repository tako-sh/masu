#!/usr/bin/env bash
set -Eeuo pipefail
export XDG_RUNTIME_DIR=/run/user/1000 DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus
trap 'journalctl -b --no-pager -n 160' ERR
systemctl start user@1000.service
# The minimal guest has no udev rules for the rootless network helper.
chgrp ubuntu /dev/net/tun
chmod 0660 /dev/net/tun
mkdir results
chown ubuntu:ubuntu /bench results
as_user() {
    runuser -u ubuntu -- env XDG_RUNTIME_DIR="$XDG_RUNTIME_DIR" DBUS_SESSION_BUS_ADDRESS="$DBUS_SESSION_BUS_ADDRESS" \
        REPLICA="$REPLICA" MEMORY_ENGINE="$KIND" "$@"
}
# Only start the engine being measured on memory VMs.
if [[ $KIND == docker || $KIND == timing || $KIND == check ]]; then
    systemctl start docker
    as_user docker version
fi
if [[ $KIND == podman || $KIND == timing || $KIND == check ]]; then
    as_user podman info
fi
load=()
if [[ $KIND != docker && $KIND != podman ]]; then
    started=$(date +%s%N)
    as_user systemctl --user start roka-runtime
    echo "$(( $(date +%s%N) - started ))" >results/service-start-ns
    as_user roka-runtime runtime-ctl check
    load=(--load)
fi
printf 'FROM scratch\nCOPY probe /probe\nCMD ["/probe"]\n' >fixture/Dockerfile
image=localhost/roka-probe:test
as_user roka build fixture -t "$image" --docker-tar /bench/probe.tar "${load[@]}"
for engine in podman docker; do
    if [[ $KIND == "$engine" || $KIND == timing || $KIND == check ]]; then
        as_user "$engine" load -i probe.tar
    fi
done
case $KIND in
    check)
        for engine in roka podman docker; do
            as_user "$engine" run --rm "$image" /probe | grep -Ex '[0-9]+'
        done ;;
    timing)
        as_user python3 -Bu benchmarks/compare.py
        if [[ $REPLICA == 1 ]]; then
            dnsmasq --no-resolv --no-hosts --listen-address=127.0.0.1 --bind-interfaces --host-record=example.com,192.0.2.1,2001:db8::1
            as_user bash benchmarks/network.sh
        fi ;;
    *) as_user python3 -Bu benchmarks/memory.py ;;
esac
python3 -B benchmarks/bencher.py emit
