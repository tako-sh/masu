#!/bin/bash
# macOS 15+ with hardware virtualization. Run from the extracted archive.
set -euo pipefail
masu="$PWD/masu"
test "$(uname -sm)" = 'Darwin arm64'
"$PWD/masu-vm" --check | grep -q 'true$' || { echo "Hardware virtualization unavailable" >&2; exit 1; }
# Isolate this test from the user's containers and images.
root=$(mktemp -d /tmp/masu.XXXXXXXX)
export HOME="$root"
name="probe-$$"
cleanup() {
    if [[ $("$masu" machine status) == running ]]; then
        "$masu" stop "$name" 2>/dev/null || true
        "$masu" rm "$name" 2>/dev/null || true
        "$masu" machine stop || return
    fi
    rm -rf "$root"
}
trap cleanup EXIT
mkdir "$root/project"
printf 'FROM alpine:latest\nCOPY hello /hello\nCMD ["cat", "/hello"]\n' > "$root/project/Dockerfile"
echo "hello from the Mac" > "$root/project/hello"
"$masu" build "$root/project" -t smoke
test "$("$masu" run --rm smoke)" = "hello from the Mac"
"$masu" machine stop
test "$("$masu" run --rm smoke)" = "hello from the Mac"
"$masu" run -d --name "$name" -p 18081:8080 smoke busybox httpd -f -p 8080 -h /
if "$masu" machine stop; then echo "Stopped an active VM" >&2; exit 1; fi
test "$(curl -fsS --retry 10 --retry-all-errors --retry-delay 1 http://127.0.0.1:18081/hello)" = "hello from the Mac"
"$masu" exec "$name" cat /hello
"$masu" stop "$name"
"$masu" rm "$name"
"$masu" machine stop
echo "Mac smoke test passed"
