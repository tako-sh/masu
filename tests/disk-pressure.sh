#!/usr/bin/env bash
# Force the packaged COPY encoder to hit the kernel's ENOSPC path on a
# private blob filesystem, then retry against the same builder store.
set -euo pipefail
[[ ${GITHUB_ACTIONS:-} == true && ${RUNNER_ENVIRONMENT:-} == github-hosted ]]
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cd "$work"
mkdir -p context store/blobs
cp "$(command -v busybox)" context/busybox
printf 'FROM scratch\nCOPY busybox /bin/busybox\nCOPY payload /payload\n' > context/Dockerfile
printf 'prior contents\n' > prior
cp prior context/payload

# Keep the store root on a filesystem with room for its free-space preflight.
# This mount disappears with the namespace. Only its 16 MiB can be consumed
# by the reserve and the layer writer.
unshare --map-root-user --mount --propagation private bash -euo pipefail <<'SH'
export LC_ALL=C
mount -t tmpfs -o size=16m,mode=0700,nosuid,nodev,noexec tmpfs store/blobs
mountpoint -q store/blobs
test "$(stat -f -c %T store/blobs)" = tmpfs
build() {
    roka build context --store "$PWD/store" --docker-tar "$PWD/image.tar" "$@"
}
build > prior.id
sha256sum image.tar store/blobs/sha256/* > prior.sha256

# A new, incompressible layer cannot fit in the remaining four MiB.
dd if=/dev/urandom of=context/payload bs=1M count=5 status=none
fallocate -l 12M store/blobs/reserve
if build > failed.id 2>error; then
    echo "Build succeeded on an exhausted blob filesystem" >&2
    exit 1
fi
cat error
grep -Eq 'No space left on device|os error 28' error
test ! -s failed.id
sha256sum -c prior.sha256
mv image.tar prior.tar

# Release only the reserve. Do not clear receipts or reconstruct the store.
: > store/blobs/reserve
build > retry.id
test "$(cat retry.id)" != "$(cat prior.id)"
mv image.tar retry.tar
test "$(build --no-cache)" = "$(cat retry.id)"
cmp retry.tar image.tar
SH

# Import into the installed engine outside the mount namespace and check
# actual file contents in both images, including the previous successful one.
verify() {
    local tag="localhost/roka-pressure:$1" id
    id=$(roka load -i "$2" -t "$tag")
    test "$id" = "$(cat "$1.id")"
    roka run --rm "$tag" /bin/busybox cat /payload > actual
    cmp "$3" actual
    roka image rm "$tag"
    roka image rm "$id"
}
verify prior prior.tar prior
verify retry retry.tar context/payload
echo "Disk exhaustion, prior image and full retry passed"
