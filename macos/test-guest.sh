#!/bin/bash
# Test a copy of the same disk without requiring nested virtualization on CI.
set -euo pipefail
cd "$1"
cp --sparse=always root.img smoke.img
truncate -s 4G data.img
cat >smoke <<'SCRIPT'
#!/bin/bash
set -ex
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
as_user roka build /mnt/roka/project -t probe
as_user roka run --rm probe | grep -E '^[0-9]+$'
test -d /home/roka/.local/share/roka-runtime
findmnt /home
as_user systemctl --user is-active roka-bridge.socket
echo ROKA_SMOKE_OK
if grep -q roka.test-vsock /proc/cmdline; then sleep 60; fi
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
mkdir -p share/project
gcc -Os -static -s -o share/project/probe ../benchmarks/probe.c
printf 'FROM scratch\nCOPY probe /probe\nCMD ["/probe"]\n' >share/project/Dockerfile
sudo /usr/libexec/virtiofsd --socket-path="$PWD/fs.sock" --shared-dir="$PWD/share" \
    --socket-group="$(id -gn)" &
fs=$!
trap 'sudo kill "$fs" 2>/dev/null || true' EXIT
for i in {1..100}; do [[ -S fs.sock ]] && break; sleep .1; done
test -S fs.sock
vsock=()
if sudo modprobe vhost_vsock && test -e /dev/vhost-vsock; then
    # Only on a dedicated, disposable GitHub runner.
    sudo setfacl -m "u:$USER:rw" /dev/vhost-vsock
    vsock=(-device vhost-vsock-pci,guest-cid=73)
else
    echo "::warning::Runner has no vhost-vsock device. Skipping host connection test."
fi
debugfs -w -f - smoke.img <<'DEBUG'
write smoke /smoke
write smoke.service /etc/systemd/system/smoke.service
symlink /etc/systemd/system/multi-user.target.wants/smoke.service ../smoke.service
DEBUG
timeout 300 qemu-system-aarch64 -M virt -cpu max -accel tcg -m 2048 -smp 2 -no-reboot -nographic \
    -object memory-backend-memfd,id=mem,size=2G,share=on -numa node,memdev=mem \
    -chardev socket,id=fs,path=fs.sock -device vhost-user-fs-pci,chardev=fs,tag=roka \
    "${vsock[@]}" -kernel kernel -initrd initrd \
    -append "console=ttyAMA0 root=/dev/vda rw rootwait panic=1 ${vsock:+roka.test-vsock}" \
    -drive file=smoke.img,if=virtio,format=raw -drive file=data.img,if=virtio,format=raw \
    -nic user,model=virtio-net-pci >boot.log 2>&1 &
vm=$!
tail --pid="$vm" -f boot.log &
while kill -0 "$vm" 2>/dev/null && ! grep -q ROKA_SMOKE_OK boot.log; do sleep 1; done
if grep -q ROKA_SMOKE_OK boot.log && ((${#vsock[@]})); then
    python3 ../macos/test-bridge.py
fi
wait "$vm"
grep -q ROKA_SMOKE_OK boot.log
