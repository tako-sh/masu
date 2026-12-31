#!/usr/bin/env bash
set -euo pipefail
[[ $$ = 1 && ${container:-} = bencher ]]
mkdir -p /dev/pts /dev/shm /sys/fs/cgroup
mount -t devpts devpts /dev/pts
mount -t tmpfs tmpfs /dev/shm
mount -t cgroup2 cgroup2 /sys/fs/cgroup
# Check the actual operations needed by the standalone runtime before any measurements.
nft -c 'table inet probe {
    chain check_forward { type filter hook forward priority 0; fib saddr . iif oif missing drop; }
    chain check_nat { type nat hook postrouting priority srcnat; oifname "tap0" masquerade; }
}' || { echo 'Bencher kernel needs nftables inet, FIB and masquerade support for Roka' >&2; exit 1; }
ip link set lo up
# Give pasta a default route with no connection to the outside world.
ip link add bench0 type veth peer name bench1
ip addr add 192.0.2.1/30 dev bench0
ip link set bench0 up
ip link set bench1 up
ip route add default via 192.0.2.2
rm -f /etc/resolv.conf
printf "127.0.0.1 localhost\n::1 localhost\n" >/etc/hosts
echo 'nameserver 127.0.0.1' >/etc/resolv.conf
mkdir -p /etc/systemd/system.conf.d
printf '[Manager]\nDefaultTimeoutStartSec=20s\nDefaultTimeoutStopSec=10s\n' >/etc/systemd/system.conf.d/bench.conf
exec /usr/lib/systemd/systemd --system --unit=bench.service --log-target=console --show-status=no
