#!/bin/bash
# Test a copy of the same disk without requiring nested virtualization on CI.
set -euo pipefail
cd "$1"
cp --sparse=always root.img smoke.img
truncate -s 4G data.img
cat >smoke <<'SCRIPT'
#!/bin/bash
set -ex
trap 'echo MASU_SMOKE_FAILED; systemctl --no-block poweroff' ERR
export XDG_RUNTIME_DIR=/run/user/1000
for i in {1..100}; do
    [ -S "$XDG_RUNTIME_DIR/bus" ] && break
    sleep .2
done
as_user() { runuser -u masu -- env XDG_RUNTIME_DIR=/run/user/1000 DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus "$@"; }
as_user systemctl --user start masu-runtime.service || { journalctl --no-pager -n 70; false; }
as_user masu-runtime runtime-ctl check
mkdir -p /tmp/fixture
echo "FROM scratch" >/tmp/fixture/Dockerfile
echo "COPY probe /probe" >>/tmp/fixture/Dockerfile
echo 'CMD ["/probe"]' >>/tmp/fixture/Dockerfile
cp /probe /tmp/fixture/probe
as_user masu build /tmp/fixture -t probe
as_user masu run --rm probe | grep -E '^[0-9]+$'
test -d /home/masu/.local/share/masu-runtime
findmnt /home
echo MASU_SMOKE_OK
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
gcc -Os -static -s -o probe ../benchmarks/probe.c
debugfs -w -f - smoke.img <<'DEBUG'
write smoke /smoke
write probe /probe
write smoke.service /etc/systemd/system/smoke.service
symlink /etc/systemd/system/multi-user.target.wants/smoke.service ../smoke.service
DEBUG
timeout 300 qemu-system-aarch64 -M virt -cpu max -accel tcg -m 2048 -smp 2 -no-reboot -nographic \
    -kernel kernel -initrd initrd -append 'console=ttyAMA0 root=/dev/vda rw rootwait panic=1' \
    -drive file=smoke.img,if=virtio,format=raw -drive file=data.img,if=virtio,format=raw \
    -nic user,model=virtio-net-pci | tee boot.log
grep -q MASU_SMOKE_OK boot.log
