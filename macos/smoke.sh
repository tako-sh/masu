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
"$roka" save smoke -o "$root/smoke.tar"
"$roka" load -i "$root/smoke.tar" -t restored
test "$("$roka" run --rm restored)" = "hello from the Mac"
"$roka" image rm restored
test "$("$roka" run --rm smoke)" = "hello from the Mac"
"$roka" machine stop
test "$("$roka" run --rm smoke)" = "hello from the Mac"
# Lose the local client while guest cleanup is deliberately slow. The next
# run must be able to reuse its port without an explicit rm or VM restart.
"$roka" run --rm --name "$name" -p 18081:8080 smoke sh -c \
    'trap "sleep 1; exit 0" TERM; echo ready; while :; do sleep 1; done' > "$root/ready" &
client=$!
for _ in {1..100}; do
    [[ -s "$root/ready" ]] && break
    sleep 0.1
done
grep -qx ready "$root/ready"
kill "$client"
wait "$client" 2>/dev/null || true
for _ in {1..150}; do
    "$roka" inspect "$name" >/dev/null 2>&1 || break
    sleep 0.1
done
"$roka" run -d --name "$name" -p 18081:8080 smoke busybox httpd -f -p 8080 -h /
if "$roka" machine stop; then echo "Stopped an active VM" >&2; exit 1; fi
test "$(curl -fsS --retry 10 --retry-all-errors --retry-delay 1 http://127.0.0.1:18081/hello)" = "hello from the Mac"
"$roka" exec "$name" cat /hello
test "$(printf stream | "$roka" exec -i "$name" cat)" = stream
# Keep the response larger than the bridge buffers. Repeating start must
# preserve the existing connection, even if a new one would also work.
"$roka" exec "$name" dd if=/dev/zero of=/tmp/stream bs=1048576 count=8
python3 - "$roka" "$name" <<'PY'
from contextlib import closing
from http.client import HTTPConnection
import socket
import subprocess
import sys

with closing(HTTPConnection("127.0.0.1", 18081, timeout=10)) as conn:
    conn.connect()
    conn.sock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 16384)
    conn.request("GET", "/tmp/stream")
    with conn.getresponse() as response:
        if response.status != 200 or response.read(1) != b"\0":
            sys.exit("Cannot establish forwarded stream")
        subprocess.run([sys.argv[1], "start", sys.argv[2]], check=True, timeout=15)
        if len(response.read()) != 8 * 1024 * 1024 - 1:
            sys.exit("Repeated start interrupted the forwarded stream")
PY
"$roka" stop "$name"
"$roka" rm "$name"
"$roka" machine stop
echo "Mac smoke test passed"
