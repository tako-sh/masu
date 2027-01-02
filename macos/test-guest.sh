#!/bin/bash
# Test a copy of the same disk without requiring nested virtualization on CI.
set -euo pipefail
cd "$1"
truncate -s 4G data.img
cat >smoke <<'SCRIPT'
#!/bin/bash
set -ex -o pipefail
trap 'echo ROKA_SMOKE_FAILED; systemctl --no-block poweroff' ERR
export XDG_RUNTIME_DIR=/run/user/1000
for i in {1..100}; do
    [ -S "$XDG_RUNTIME_DIR/bus" ] && break
    sleep .2
done
as_user() { runuser -u roka -- env XDG_RUNTIME_DIR=/run/user/1000 DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus "$@"; }
as_user systemctl --user start roka-runtime.service || { journalctl --no-pager -n 70; false; }
as_user roka-runtime runtime-ctl check
findmnt -t virtiofs /mnt/roka
test -f /mnt/roka/project/probe
ip -4 address show dev lo | grep -F '192.0.2.2/32'
install -m755 /mnt/roka/notify-test /tmp/notify-test
as_user /tmp/notify-test
findmnt /home
as_user systemctl --user is-active roka-bridge.socket
as_user systemctl --user start roka-bridge.service
boot=$(cat /proc/sys/kernel/random/boot_id)
if grep -qw roka.restore /proc/cmdline; then
    # The OS disk is fresh. Only /home survives the first boot.
    previous=$(cat /home/roka/boot-id)
    test -n "$previous"
    test "$previous" != "$boot"
    test "$(as_user roka ps -a --json)" = '[]'
    image=$(cat /home/roka/image-id)
    as_user roka image inspect "$image" >/dev/null
    test "$(as_user roka run --rm --name writer --user 1000:1000 -v records:/data:ro "$image" \
        /busybox cat /data/value)" = "$previous"
    test "$(as_user roka run --rm -v records:/data:ro probe /busybox stat -c '%u:%g:%a' /data/value)" = 1000:1000:600
    as_user roka volume rm records
    echo "Verified guest boot $previous -> $boot"
    echo ROKA_RESTORE_OK
else
    # A scratch-only build cannot detect missing DHCP, DNS or CA certificates.
    ip -4 route show default | grep -q '^default '
    test "$(readlink /etc/resolv.conf)" = /run/systemd/resolve/stub-resolv.conf
    grep -q '^nameserver ' /etc/resolv.conf
    as_user timeout 90 roka build /mnt/roka/alpine -t registry-probe
    as_user roka run --rm registry-probe cat /hello | grep -Fx 'hello from the Mac'
    as_user roka run --rm registry-probe cat /etc/hosts | grep -F '192.0.2.2 host.docker.internal'
    # Drain every answer so the runtime can finish writing under pipefail.
    as_user roka run --rm --network external registry-probe /bin/busybox nslookup registry-1.docker.io |
        grep -F 'Non-authoritative answer' >/dev/null
    as_user roka build /mnt/roka/project -t probe > /home/roka/image-id
    as_user roka run --rm probe | grep -E '^[0-9]+$'
    # An x86-64 ELF in a scratch rootfs exercises the pinned interpreter
    # during a build, a direct launch and a Compose launch. No registry
    # pull or emulator binary in the image can mask missing guest setup.
    grep '^flags: .*F' /proc/sys/fs/binfmt_misc/qemu-x86_64
    # Build output includes the RUN command's stdout before the final image ID.
    x86_id=$(as_user roka build --platform linux/amd64 /mnt/roka/amd64 -t x86-probe | tail -n 1)
    [[ $x86_id =~ ^sha256:[0-9a-f]{64}$ ]]
    as_user roka run --rm --platform linux/amd64 x86-probe | grep -Fx x86_64
    if as_user roka run --rm --platform linux/arm64 "$x86_id" 2>/tmp/wrong-platform; then false; fi
    grep -Fx 'roka: image ID does not match linux/arm64' /tmp/wrong-platform
    stack=(roka compose -p foreign -f /mnt/roka/amd64/compose.yaml)
    as_user "${stack[@]}" up -d --wait --wait-timeout 45
    as_user "${stack[@]}" exec -T x86 /arch | grep -Fx x86_64
    as_user "${stack[@]}" down
    systemctl is-active roka-trim.socket
    # Exercise the fixed operation even without a host vsock device.
    as_user perl -MIO::Socket::UNIX -e '
        my $s = IO::Socket::UNIX->new(Peer => "/run/roka-trim.sock") or die $!;
        my $reply = <$s>;
        die "guest trim failed" unless $reply =~ m{^/home:};
    '
    as_user roka run --rm x86-probe | grep -Fx x86_64
    # Run even on hosts without vhost-vsock. Check the guest supervisor
    # before the first 60s image interval elapses.
    as_user roka run -d --name monitored -v /mnt/roka/project:/src:ro -v /mnt/roka/work:/work probe /probe hold
    as_user roka exec monitored /busybox cat /src/Dockerfile | grep -Fx 'FROM scratch'
    if as_user roka exec monitored /busybox touch /src/changed; then false; fi
    as_user roka exec monitored /busybox sh -c 'echo from-task > /work/live'
    grep -Fx from-task /mnt/roka/work/live
    echo from-host > /mnt/roka/work/live
    as_user roka exec monitored /busybox cat /work/live | grep -Fx from-host
    deadline=$((SECONDS + 25))
    until as_user roka health monitored | grep -F '"health":"healthy"' >/dev/null; do
        if (( SECONDS >= deadline )); then false; fi
        sleep 1
    done
    as_user roka stats monitored > /tmp/stats
    grep -E '"memory_bytes":[1-9][0-9]*' /tmp/stats
    grep -E '"write_bytes":[0-9]+' /tmp/stats
    grep -E '"tx_bytes":[0-9]+' /tmp/stats
    as_user roka stop -t 1 monitored
    as_user roka rm monitored
    # Native CLI use must never start the Docker API. Exercise its private
    # socket directly if the runner cannot send a first request over vsock.
    if as_user systemctl --user is-active --quiet roka-docker.service; then false; fi
    if ! grep -q roka.test-vsock /proc/cmdline; then
        as_user systemctl --user start roka-docker.service
        as_user timeout 15 perl -MIO::Socket::UNIX -e '
            my $s;
            until ($s = IO::Socket::UNIX->new(Peer => "$ENV{XDG_RUNTIME_DIR}/roka-oci/docker.sock")) {
                select undef, undef, undef, 0.1;
            }
            print {$s} "GET /_ping HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
            local $/;
            my $reply = <$s>;
            die "Docker ping failed" unless $reply =~ m{^HTTP/1\.1 200 } && $reply =~ /OK$/;
        '
    fi
    echo ROKA_SMOKE_OK
    if grep -q roka.test-vsock /proc/cmdline; then sleep 60; fi

    # Leave an exited writer and a private non-root file for the second boot.
    echo "$boot" > /home/roka/boot-id
    as_user roka run --name writer -v records:/data probe /busybox sh -ec '
        echo "$1" > /data/value
        /busybox chmod 755 /data
        /busybox chmod 600 /data/value
        /busybox chown 1000:1000 /data/value
    ' writer "$boot"
    as_user roka inspect writer >/dev/null
    echo ROKA_VOLUME_READY
fi
systemctl --no-block poweroff
SCRIPT
cat >smoke.service <<'UNIT'
[Unit]
After=systemd-user-sessions.service
[Service]
ExecStart=/bin/bash /smoke
StandardOutput=journal+console
StandardError=journal+console
UNIT
mkdir -p share/project share/alpine share/work share/amd64
x86_64-linux-gnu-gcc -static -Os -s -x c -o share/amd64/arch - <<'C'
#include <stdio.h>
#include <string.h>
#include <sys/utsname.h>
#include <unistd.h>
int main(int argc, char **argv) {
    struct utsname u;
    if (uname(&u) || strcmp(u.machine, "x86_64")) return 1;
    puts(u.machine);
    if (argc > 1 && !strcmp(argv[1], "hold")) sleep(90);
    return 0;
}
C
cat >share/amd64/Dockerfile <<'DOCKER'
FROM scratch
COPY arch /arch
RUN ["/arch"]
CMD ["/arch"]
DOCKER
cat >share/amd64/compose.yaml <<'COMPOSE'
services:
  x86:
    image: x86-probe
    pull_policy: never
    platform: linux/amd64
    command: [/arch, hold]
COMPOSE
chmod 777 share/work
printf 'FROM alpine:latest\nRUN apk add --no-cache ca-certificates >/dev/null\nCOPY hello /hello\n' >share/alpine/Dockerfile
echo 'hello from the Mac' >share/alpine/hello
gcc -Os -static -s -o share/notify-test ../macos/test-notify.c
gcc -Os -static -s -o share/project/probe ../benchmarks/probe.c
cp "$(command -v busybox)" share/project/busybox
printf 'FROM scratch\nCOPY probe /probe\nCOPY busybox /busybox\nHEALTHCHECK --interval=60.0s --start-interval=500µs CMD ["/busybox", "true"]\nCMD ["/probe"]\n' >share/project/Dockerfile
vsock=()
if sudo modprobe vhost_vsock && test -e /dev/vhost-vsock; then
    # Only on a dedicated, disposable GitHub runner.
    sudo setfacl -m "u:$USER:rw" /dev/vhost-vsock
    vsock=(-device "vhost-vsock-pci,guest-cid=73")
else
    echo "::warning::Runner has no vhost-vsock device. Skipping host connection test."
fi
# Replace the system disk on each boot, just as the Mac host does on upgrade.
boot() (
    local phase=$1 flags=$2 socket=$1.sock
    cp --sparse=always root.img smoke.img
    debugfs -w -f - smoke.img <<'DEBUG'
write smoke /smoke
write smoke.service /etc/systemd/system/smoke.service
symlink /etc/systemd/system/multi-user.target.wants/smoke.service ../smoke.service
DEBUG
    sudo /usr/libexec/virtiofsd --socket-path="$PWD/$socket" --shared-dir="$PWD/share" \
        --socket-group="$(id -gn)" &
    fs=$!
    # shellcheck disable=SC2317 # invoked by the EXIT trap
    cleanup() {
        if [[ -n ${vm:-} ]] && kill -0 "$vm" 2>/dev/null; then
            kill "$vm" || true
            wait "$vm" || true
        fi
        sudo kill "$fs" 2>/dev/null || true
    }
    trap cleanup EXIT
    for _ in {1..100}; do [[ -S $socket ]] && break; sleep .1; done
    test -S "$socket"
    timeout 480 qemu-system-aarch64 -M virt -cpu max -accel tcg -m 2048 -smp 2 -no-reboot -nographic \
        -object memory-backend-memfd,id=mem,size=2G,share=on -numa node,memdev=mem \
        -chardev socket,id=fs,path="$socket" -device vhost-user-fs-pci,chardev=fs,tag=roka \
        "${vsock[@]}" -kernel kernel -initrd initrd \
        -append "console=ttyAMA0 root=/dev/vda rw rootwait panic=1 $flags" \
        -drive file=smoke.img,if=virtio,format=raw -drive file=data.img,if=virtio,format=raw,discard=unmap \
        -nic user,model=virtio-net-pci >"$phase.log" 2>&1 &
    vm=$!
    tail --pid="$vm" -f "$phase.log" &
    if [[ $phase == first && ${#vsock[@]} -gt 0 ]]; then
        while kill -0 "$vm" 2>/dev/null && ! grep -q ROKA_SMOKE_OK "$phase.log"; do sleep 1; done
        grep -q ROKA_SMOKE_OK "$phase.log"
        python3 ../macos/test-bridge.py
    fi
    wait "$vm"
)
boot first "${vsock:+roka.test-vsock}"
grep -q ROKA_VOLUME_READY first.log
vsock=()
boot second roka.restore
grep -q ROKA_RESTORE_OK second.log
