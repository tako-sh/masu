#!/bin/bash
# macOS 15+ with hardware virtualization. Run from the extracted archive.
set -euo pipefail
roka="$PWD/roka"
test "$(uname -sm)" = 'Darwin arm64'
"$PWD/roka-vm" --check | grep -q 'true$' || { echo "Hardware virtualization unavailable" >&2; exit 1; }
# Isolate this test from the user's containers and images.
root=$(mktemp -d /tmp/roka.XXXXXXXX)
export HOME="$root"
name="probe-$$"
cleanup() {
    if [[ $("$roka" machine status) == running ]]; then
        "$roka" stop "$name" 2>/dev/null || true
        "$roka" rm "$name" 2>/dev/null || true
        "$roka" machine stop || return
    fi
    rm -rf "$root"
}
trap cleanup EXIT
mkdir "$root/project"
printf 'FROM alpine:latest\nCOPY hello /hello\nCMD ["cat", "/hello"]\n' > "$root/project/Dockerfile"
echo "hello from the Mac" > "$root/project/hello"
"$roka" build "$root/project" -t smoke
test "$("$roka" run --rm smoke)" = "hello from the Mac"
"$roka" machine stop
test "$("$roka" run --rm smoke)" = "hello from the Mac"
"$roka" run -d --name "$name" -p 18081:8080 smoke busybox httpd -f -p 8080 -h /
if "$roka" machine stop; then echo "Stopped an active VM" >&2; exit 1; fi
test "$(curl -fsS --retry 10 --retry-all-errors --retry-delay 1 http://127.0.0.1:18081/hello)" = "hello from the Mac"
"$roka" exec "$name" cat /hello
"$roka" stop "$name"
"$roka" rm "$name"
"$roka" machine stop
echo "Mac smoke test passed"
