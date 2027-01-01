#!/bin/bash
# macOS 15+ with hardware virtualization. Run from the extracted candidate.
set -euo pipefail
candidate=$(pwd -P)
previous=
if (( $# )); then
    [[ $# == 2 && $1 == --previous && -n "$2" ]] || {
        echo 'Usage: bash smoke.sh [--previous EXTRACTED_BUNDLE]' >&2
        exit 2
    }
    previous=$(cd -- "$2" && pwd -P)
    for bundle in "$previous" "$candidate"; do
        [[ -x "$bundle/roka" && -x "$bundle/roka-vm" && -s "$bundle/revision" &&
            -s "$bundle/guest/root.img" && -s "$bundle/guest/kernel" && -s "$bundle/guest/initrd" ]] || {
            echo "Incomplete bundle at $bundle" >&2
            exit 2
        }
    done
    if [[ $(cat "$previous/revision") == "$(cat "$candidate/revision")" ]]; then
        echo 'Upgrade validation needs two distinct bundle revisions' >&2
        exit 2
    fi
fi
test "$(uname -sm)" = 'Darwin arm64'
command -v python3 >/dev/null
# Isolate this test from the user's containers and images.
root=$(mktemp -d /tmp/roka.XXXXXXXX)
export HOME="$root"
roka="$candidate/roka"
name="probe-$$"
client=
cleanup() {
    local state
    if [[ -n "$client" ]]; then
        kill "$client" 2>/dev/null || true
        wait "$client" 2>/dev/null || true
    fi
    state=$("$roka" machine status) || return 1
    if [[ "$state" == running ]]; then
        if [[ -f "$root/compose.yaml" ]]; then
            "$roka" compose -f "$root/compose.yaml" down 2>/dev/null || true
        fi
        "$roka" stop "$name" 2>/dev/null || true
        "$roka" rm "$name" 2>/dev/null || true
        "$roka" machine stop || return 1
    elif [[ "$state" != stopped ]]; then
        return 1
    fi
    # A failed boot can leave the helper holding the disk before the
    # controller's status socket opens. Never unlink a disk still in use.
    if [[ -f "$root/.roka/machine.lock" ]]; then
        python3 - "$root/.roka/machine.lock" <<'PYLOCK' || return 1
import fcntl
import sys
import time

with open(sys.argv[1], "r+b") as lock:
    for _ in range(20):
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            break
        except BlockingIOError:
            time.sleep(0.1)
    else:
        sys.exit("VM disk still in use")
PYLOCK
    fi
    rm -rf "$root"
}
finish() {
    local result=$?
    cleanup || { echo "Cannot confirm VM cleanup. Retained HOME=$root" >&2; exit 1; }
    if [[ "$result" == 0 ]]; then echo "Mac smoke test passed"; fi
}
trap finish EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

check_host() {
    "$1/roka-vm" --check | grep -q 'true$' || { echo "Hardware virtualization unavailable" >&2; exit 1; }
}

# An already running controller would keep using the old guest and helper.
switch_bundle() {
    "$roka" machine stop
    roka="$1/roka"
    test "$("$roka" machine status)" = stopped
}

build_and_write() {
    echo "$2" > "$root/project/hello"
    "$roka" build "$root/project" -t "$1"
    "$roka" run --rm -v records:/data "$1" cp /hello "/data/$1"
}

check_saved() {
    # Check the local tag before run can fall back to a registry pull.
    "$roka" image inspect "$1" >/dev/null
    local actual
    if ! actual=$("$roka" run --rm -v records:/data:ro "$1" sh -ec 'cmp /hello "$1"; cat /hello' sh "/data/$1") ||
        [[ "$actual" != "$2" ]]; then
        echo "Unexpected image or volume contents for $1 using $roka" >&2
        exit 1
    fi
}

check_host "$candidate"
mkdir "$root/project"
# Current Alpine BusyBox images have no httpd applet, so serve fixed responses
# with nc. Pause after the first stream byte so start runs while it is open.
cat > "$root/project/serve" <<'SERVE'
#!/bin/sh
read -r request || exit
path=${request#* }
path=${path%% *}
while read -r header; do
  [ "${#header}" -le 1 ] && break
done
case "$path" in
  /hello) printf 'HTTP/1.0 200 OK\r\nContent-Length: 18\r\n\r\nhello from the Mac' ;;
  /tmp/stream)
    printf 'HTTP/1.0 200 OK\r\nContent-Length: 8388608\r\n\r\n'
    head -c 1 /tmp/stream
    sleep 1
    tail -c +2 /tmp/stream
    ;;
  *) printf 'HTTP/1.0 404 Not Found\r\nContent-Length: 0\r\n\r\n' ;;
esac
SERVE
chmod 755 "$root/project/serve"
printf 'FROM alpine:latest\nCOPY hello /hello\nCOPY serve /serve\nCMD ["cat", "/hello"]\n' > "$root/project/Dockerfile"
if [[ -n "$previous" ]]; then
    check_host "$previous"
    echo "Testing upgrade from $(cat "$previous/revision") to $(cat "$candidate/revision")"
    roka="$previous/roka"
    build_and_write before "before upgrade"
    switch_bundle "$candidate"
    check_saved before "before upgrade"
fi
build_and_write smoke "hello from the Mac"
test "$("$roka" run --rm smoke cat /proc/sys/vm/percpu_pagelist_high_fraction)" = 512
"$roka" save smoke -o "$root/smoke.tar"
"$roka" load -i "$root/smoke.tar" -t restored
test "$("$roka" run --rm restored)" = "hello from the Mac"
"$roka" image rm restored
test "$("$roka" run --rm smoke)" = "hello from the Mac"
switch_bundle "$candidate"
check_saved smoke "hello from the Mac"
# Build from a Mac directory, resolve a host variable and forward a guest
# ephemeral port. A second up must reuse the existing host listener.
cat > "$root/compose.yaml" <<'COMPOSE'
name: smoke-project
services:
  web:
    build: ./project
    ports: ["8080"]
    command: [busybox, nc, -lk, -p, "8080", -e, /serve]
    environment: ["MESSAGE=${ROKA_SAMPLE:?}"]
COMPOSE
export ROKA_SAMPLE=from-host
stack=("$roka" compose -f "$root/compose.yaml")
"${stack[@]}" up --build -d
addr=$("${stack[@]}" port web 8080)
test "$(curl -fsS --retry 10 --retry-all-errors --retry-delay 1 "http://$addr/hello")" = "hello from the Mac"
"${stack[@]}" up --no-build -d
test "$("${stack[@]}" port web 8080)" = "$addr"
test "$("${stack[@]}" exec -T web printenv MESSAGE)" = from-host
"${stack[@]}" down

# A Docker API client can start a guest container with a forwarded port.
# No Docker installation or change to the user's current context is needed.
sock="$root/.roka/docker.sock"
test ! -e "$sock"
"$roka" machine docker &
client=$!
api=(curl --noproxy '*' --unix-socket "$sock" --max-time 30 -fsS)
test "$("${api[@]}" --retry 10 --retry-all-errors --retry-delay 1 http://localhost/_ping)" = OK
"${api[@]}" -H 'Content-Type: application/json' -d '{
    "Image":"smoke","Cmd":["busybox","nc","-lk","-p","8080","-e","/serve"],
    "HostConfig":{"PortBindings":{"8080/tcp":[{"HostPort":"18081"}]}}
}' "http://localhost/containers/create?name=$name"
"${api[@]}" -X POST "http://localhost/containers/$name/start"
test "$(curl -fsS --retry 10 --retry-all-errors --retry-delay 1 http://127.0.0.1:18081/hello)" = "hello from the Mac"
"${api[@]}" -X POST "http://localhost/containers/$name/stop?t=1"
"${api[@]}" -X DELETE "http://localhost/containers/$name"
kill "$client"
wait "$client" 2>/dev/null || true
client=
for _ in {1..100}; do
    [[ ! -e "$sock" ]] && break
    sleep 0.1
done
test ! -e "$sock"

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
client=
for _ in {1..150}; do
    "$roka" inspect "$name" >/dev/null 2>&1 || break
    sleep 0.1
done
"$roka" run -d --name "$name" -p 18081:8080 smoke busybox nc -lk -p 8080 -e /serve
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
if [[ -n "$previous" ]]; then
    echo "Testing rollback to $(cat "$previous/revision")"
    switch_bundle "$previous"
    check_saved before "before upgrade"
    check_saved smoke "hello from the Mac"
fi
"$roka" machine stop
