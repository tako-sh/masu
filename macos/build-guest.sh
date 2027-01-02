#!/bin/bash
# Build on a disposable Debian/Ubuntu ARM64 runner. No privileged mounts
# survive this script. The boot image contains no host files or credentials.
set -euo pipefail
[[ $(uname -m) = aarch64 && $EUID == 0 && $# == 2 ]] || {
    echo 'Usage on Linux arm64: sudo bash macos/build-guest.sh BIN_DIR OUTPUT_DIR' >&2
    exit 1
}
bin=$(realpath "$1")
mkdir -p "$2"
out=$(realpath "$2")
temp=$(mktemp -d)
trap 'rm -rf "$temp"' EXIT
root=$temp/guest
export DEBIAN_FRONTEND=noninteractive
packages=(
    linux-image-arm64 initramfs-tools zstd systemd-sysv systemd-resolved systemd-timesyncd
    dbus-user-session libpam-systemd kmod e2fsprogs ca-certificates uidmap qemu-user
    netavark aardvark-dns slirp4netns iproute2 nftables bubblewrap skopeo libseccomp2
)
debootstrap --arch=arm64 --variant=minbase --include=ca-certificates \
    trixie "$root" https://deb.debian.org/debian || {
        tail -80 "$root/debootstrap/debootstrap.log"
        exit 1
    }
printf '#!/bin/sh\nexit 101\n' >"$root/usr/sbin/policy-rc.d"
chmod +x "$root/usr/sbin/policy-rc.d"
# Trixie packages static user-mode emulators together. Install only the
# x86-64 interpreter, its argv[0] wrapper and matching binfmt definition.
cat >"$root/etc/dpkg/dpkg.cfg.d/roka-emulation" <<'DPKG'
path-exclude=/usr/bin/qemu-*
path-include=/usr/bin/qemu-x86_64
path-exclude=/usr/libexec/qemu-binfmt/*
path-include=/usr/libexec/qemu-binfmt/x86_64-binfmt-P
path-exclude=/usr/share/qemu/binfmt.d/*
path-include=/usr/share/qemu/binfmt.d/qemu-x86_64.conf
DPKG
# Let apt resolve pre-dependencies and run the kernel postinst in a private
# mount namespace. The resulting initramfs must work on a different machine.
cp -r macos/notify "$root/tmp/notify"
unshare --mount --propagation private bash -ec '
    root=$1; shift
    mount -t proc proc "$root/proc"
    mount -t sysfs -o ro sys "$root/sys"
    mount --bind /dev "$root/dev"
    chroot "$root" apt-get update -qq
    chroot "$root" apt-get install --no-install-recommends -y "$@"
    # Compile against the installed Debian kernel. Keep build tools and
    # headers out of the distributed image.
    version=$(basename "$root"/lib/modules/*)
    headers=linux-headers-$version
    chroot "$root" apt-get install --no-install-recommends -y "$headers" make gcc
    chroot "$root" make -C "/lib/modules/$version/build" M=/tmp/notify CONFIG_DEBUG_INFO_BTF_MODULES= modules
    install -Dm644 "$root/tmp/notify/roka_notify.ko" "$root/lib/modules/$version/extra/roka_notify.ko"
    rm -rf "$root/tmp/notify"
    chroot "$root" apt-get purge --auto-remove -y "$headers" make gcc
    chroot "$root" depmod "$version"
    # Only the Virtio disk and ext4 are needed to reach the root filesystem.
    # Keep the distribution kernel and its other modules on disk.
    echo MODULES=list >"$root/etc/initramfs-tools/conf.d/roka"
    printf "%s\n" virtio_pci virtio_mmio virtio_blk ext4 >>"$root/etc/initramfs-tools/modules"
    chroot "$root" update-initramfs -u -k all
' guest "$root" "${packages[@]}"
rm "$root/usr/sbin/policy-rc.d"
# F pins the interpreter before containers change root. No per-image mounts.
test -x "$root/usr/libexec/qemu-binfmt/x86_64-binfmt-P"
grep -q '^:qemu-x86_64:.*:.*F' "$root/usr/share/qemu/binfmt.d/qemu-x86_64.conf"
install -Dm644 "$root/usr/share/qemu/binfmt.d/qemu-x86_64.conf" "$root/etc/binfmt.d/qemu-x86_64.conf"
install -m644 macos/roka-trim.socket macos/roka-trim@.service "$root/etc/systemd/system/"
systemctl --root="$root" enable roka-trim.socket
curl -fLSs --retry 3 https://github.com/opencontainers/umoci/releases/download/v0.6.0/umoci.linux.arm64 -o "$temp/umoci"
echo "5cfd17f2e7a4bcf9ed67ea1b955ca893d200349b9ce6a3d3707dba415f458a1f  $temp/umoci" | sha256sum -c -
install -Dm755 "$temp/umoci" "$root/usr/local/libexec/roka/umoci"
install -m755 "$bin"/{roka,roka-runtime,roka-run,roka-docker} "$root/usr/local/bin/"
install -Dm644 systemd/*.service macos/roka-bridge* macos/roka-docker.service -t "$root/etc/systemd/user"
chroot "$root" useradd -u 1000 -U -s /bin/bash -M roka
for range in subuid subgid; do
    grep -q '^roka:' "$root/etc/$range" || echo 'roka:100000:65536' >>"$root/etc/$range"
done

# Limit per-CPU free page lists to about 4 MiB total in the default VM.
# The kernel default kept tens of MiB on these lists after startup.
mkdir -p "$root/etc/sysctl.d"
# Start address detection immediately on the VM's private NAT uplink.
# Leave the probe count and the routable network readiness check intact.
cat >"$root/etc/sysctl.d/90-roka-vm.conf" <<'SYSCTL'
vm.percpu_pagelist_high_fraction = 512
net.ipv6.conf.en*.router_solicitation_delay = 0
net.ipv6.conf.eth*.router_solicitation_delay = 0
SYSCTL

# systemd 257 defers mount jobs after five mount table events in a
# second. Let the guest's boot mounts fit in one burst. Keep the rate
# limit, filesystem checks and normal service ordering in place.
mkdir -p "$root/etc/systemd/system.conf.d"
printf '[Manager]\nManagerEnvironment=SYSTEMD_DEFAULT_MOUNT_RATE_LIMIT_BURST=32\n' \
    >"$root/etc/systemd/system.conf.d/90-roka.conf"

# Rebuild the guest on upgrade, keep user-owned layers and cache on disk two.
echo '/dev/vdb /home ext4 defaults,x-systemd.makefs 0 2' >"$root/etc/fstab"
echo 'd /home/roka 0700 roka roka -' >"$root/etc/tmpfiles.d/roka.conf"
mkdir -p "$root"/{etc/systemd/system/user@.service.d,etc/systemd/user/default.target.wants,var/lib/systemd/linger,mnt/roka}
touch "$root/var/lib/systemd/linger/roka"
printf '[Service]\nDelegate=cpu memory pids cpuset io\n' >"$root/etc/systemd/system/user@.service.d/delegate.conf"
for unit in roka-runtime.service roka-bridge.socket; do
    ln -s "../$unit" "$root/etc/systemd/user/default.target.wants/$unit"
done
printf '[Match]\nName=en* eth*\n[Network]\nDHCP=ipv4\n' >"$root/etc/systemd/network/20-roka.network"
# Only the local user-mode network stack uses this VM-private address.
printf "[Match]\nName=lo\n[Network]\nAddress=192.0.2.2/32\n" >"$root/etc/systemd/network/10-roka-local.network"
systemctl --root="$root" enable systemd-networkd systemd-resolved
# Container DNS reaches the resolved stub through slirp; the marker enables
# bounded resolver waits while the VM network finishes starting.
ln -sf /run/systemd/resolve/stub-resolv.conf "$root/etc/resolv.conf"
mkdir -p "$root/etc/roka"
: >"$root/etc/roka/macos-guest"
echo roka >"$root/etc/hostname"
# Start probing the NIC alongside the host transports so DHCP can begin early.
printf 'virtio_net\nvirtiofs\nvmw_vsock_virtio_transport\n' >"$root/etc/modules-load.d/roka.conf"
echo roka_notify >>"$root/etc/modules-load.d/roka.conf"
mkdir -p "$root/etc/udev/rules.d"
echo 'KERNEL=="roka-notify", OWNER="roka", MODE="0200"' >"$root/etc/udev/rules.d/70-roka-notify.rules"
mkdir -p "$root/etc/systemd/user/roka-runtime.service.d"
cat >"$root/etc/systemd/user/roka-runtime.service.d/shares.conf" <<'EOF'
[Service]
Environment=ROKA_HOST_GATEWAY=192.0.2.2
Environment='ROKA_BIND_RULES=[{"source":"/mnt/roka/*","target":"*","writable":true}]'
EOF
echo 'roka /mnt/roka virtiofs rw,nodev,nosuid,noexec,nofail 0 0' >>"$root/etc/fstab"
kernel=$(find "$root/boot" -name 'vmlinuz-*' -print -quit)
if gzip -t "$kernel" 2>/dev/null; then
    gzip -dc "$kernel" >"$out/kernel"
else
    cp "$kernel" "$out/kernel"
fi
# VZLinuxBootLoader expects a raw arm64 Image.
test "$(od -An -j56 -N4 -tx1 "$out/kernel" | tr -d ' ')" = 41524d64
cp "$root"/boot/initrd.img-* "$out/initrd"
rm -rf "$root"/{boot/*,var/cache/apt/*,var/lib/apt/lists/*,var/log/*,var/lib/systemd/random-seed,var/lib/dbus/machine-id}
: >"$root/etc/machine-id"
truncate -s 3G "$out/root.img"
mkfs.ext4 -q -F -d "$root" "$out/root.img"
chmod 644 "$out"/{root.img,kernel,initrd}
