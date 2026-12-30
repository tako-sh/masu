#!/usr/bin/env bash
# Optional Netavark and Aardvark pair for Ubuntu 24.04. Install only the
# two verified executables, leaving the distribution's Podman stack intact.
set -euo pipefail
arch=$(dpkg --print-architecture)
case $arch in
    amd64)
        net=34820688e7c671e746d88d109d4f7a34ffbb4a013b7dd2035d2762baf8e50a79
        dns=a0d68dbd63ed3200e299bf4d032737f82e46b408905bacf7150abe357d0269e1
        ;;
    arm64)
        net=6bb2cbfe72e21168033b561b14fae0eeb60c746ea29c497f5e4d276d5654a6e4
        dns=b88c0e42571dffc940e6e7f47508032df6ce148e84697cc86d6439e5ee65b35c
        ;;
    *) echo "Unsupported architecture $arch" >&2; exit 1 ;;
esac
dpkg --compare-versions "$(dpkg-query -W -f='${Version}' libc6)" ge 2.39 || {
    echo "These builds require glibc 2.39 or later" >&2
    exit 1
}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cd "$work"
extract() {
    local name=$1 deb="${1}_${2}_$arch.deb"
    curl -fsSL --retry 3 "https://deb.debian.org/debian/pool/main/${name:0:1}/$name/$deb" -o "$deb"
    echo "$3  $deb" | sha256sum -c
    dpkg-deb -x "$deb" helpers
}
extract netavark 1.14.0-2 "$net"
extract aardvark-dns 1.14.0-3 "$dns"
helpers/usr/lib/podman/netavark --help | grep -F -- --firewall-driver
helpers/usr/lib/podman/aardvark-dns --version
sudo install -Dm755 helpers/usr/lib/podman/{netavark,aardvark-dns} -t /usr/local/libexec/roka/
