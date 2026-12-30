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
    dbus-user-session libpam-systemd kmod e2fsprogs ca-certificates uidmap
    netavark aardvark-dns slirp4netns iproute2 nftables bubblewrap skopeo libseccomp2
)
debootstrap --arch=arm64 --variant=minbase --include=ca-certificates \
    trixie "$root" https://deb.debian.org/debian || {
        tail -80 "$root/debootstrap/debootstrap.log"
        exit 1
    }
printf '#!/bin/sh\nexit 101\n' >"$root/usr/sbin/policy-rc.d"
chmod +x "$root/usr/sbin/policy-rc.d"
# Let apt resolve pre-dependencies and run the kernel postinst in a private
# mount namespace. The resulting initramfs must work on a different machine.
unshare --mount --propagation private bash -ec '
    root=$1; shift
    mount -t proc proc "$root/proc"
    mount -t sysfs -o ro sys "$root/sys"
    mount --bind /dev "$root/dev"
    chroot "$root" apt-get update -qq
    chroot "$root" apt-get install --no-install-recommends -y "$@"
    # Only the Virtio disk and ext4 are needed to reach the root filesystem.
    # Keep the distribution kernel and its other modules on disk.
    echo MODULES=list >"$root/etc/initramfs-tools/conf.d/masu"
    printf "%s\n" virtio_pci virtio_mmio virtio_blk ext4 >>"$root/etc/initramfs-tools/modules"
    chroot "$root" update-initramfs -u -k all
' guest "$root" "${packages[@]}"
rm "$root/usr/sbin/policy-rc.d"
curl -fLSs --retry 3 https://github.com/opencontainers/umoci/releases/download/v0.6.0/umoci.linux.arm64 -o "$temp/umoci"
echo "5cfd17f2e7a4bcf9ed67ea1b955ca893d200349b9ce6a3d3707dba415f458a1f  $temp/umoci" | sha256sum -c -
install -Dm755 "$temp/umoci" "$root/usr/local/libexec/masu/umoci"
install -m755 "$bin"/{masu,masu-runtime,masu-run} "$root/usr/local/bin/"
install -Dm644 systemd/*.service macos/masu-bridge* -t "$root/etc/systemd/user"
chroot "$root" useradd -u 1000 -U -s /bin/bash -M masu
for range in subuid subgid; do
    grep -q '^masu:' "$root/etc/$range" || echo 'masu:100000:65536' >>"$root/etc/$range"
done

# Rebuild the guest on upgrade, keep user-owned layers and cache on disk two.
echo '/dev/vdb /home ext4 defaults,x-systemd.makefs 0 2' >"$root/etc/fstab"
echo 'd /home/masu 0700 masu masu -' >"$root/etc/tmpfiles.d/masu.conf"
mkdir -p "$root"/{etc/systemd/system/user@.service.d,etc/systemd/user/default.target.wants,var/lib/systemd/linger,mnt/masu}
touch "$root/var/lib/systemd/linger/masu"
printf '[Service]\nDelegate=cpu memory pids cpuset\n' >"$root/etc/systemd/system/user@.service.d/delegate.conf"
for unit in masu-runtime.service masu-bridge.socket; do
    ln -s "../$unit" "$root/etc/systemd/user/default.target.wants/$unit"
done
printf '[Match]\nName=en* eth*\n[Network]\nDHCP=ipv4\n' >"$root/etc/systemd/network/20-masu.network"
systemctl --root="$root" enable systemd-networkd systemd-resolved
ln -sf /run/systemd/resolve/resolv.conf "$root/etc/resolv.conf"
echo masu >"$root/etc/hostname"
# VirtioFS and vsock are loaded independently of block and network I/O.
printf 'virtiofs\nvmw_vsock_virtio_transport\nvirtio_balloon\n' >"$root/etc/modules-load.d/masu.conf"
echo 'masu /mnt/masu virtiofs ro,nodev,nosuid,noexec,nofail 0 0' >>"$root/etc/fstab"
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
