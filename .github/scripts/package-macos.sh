#!/usr/bin/env bash
# Assemble the tested host and sparse guest from a single CI run on Linux.
set -euo pipefail

if [[ $# != 1 || ! $1 =~ ^roka-(v[0-9]+\.[0-9]+\.[0-9]+-)?macos-arm64$ ]]; then
  echo "Usage: $0 roka-macos-arm64 | roka-vVERSION-macos-arm64" >&2
  exit 2
fi
name=$1
repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
revision=${GITHUB_SHA:-$(git -C "$repo" rev-parse HEAD)}
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT

package="$work/$name"
mkdir -p "$package/guest"
tar -C "$package" -xzf host.tgz roka roka-vm
tar -C "$package/guest" -xzf guest.tgz root.img kernel initrd
printf '%s\n' "$revision" > "$package/revision"
install -m 644 "$repo/LICENSE" "$repo"/macos/{README.md,smoke.sh,benchmark.py} "$package/"
for binary in roka roka-vm; do
  test -x "$package/$binary"
  test -s "$package/$binary"
done
for image in root.img kernel initrd; do
  test -s "$package/guest/$image"
done

tar -C "$work" -cSzf "$name.tar.gz" "$name"
sha256sum "$name.tar.gz" > "$name.tar.gz.sha256"
