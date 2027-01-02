#!/usr/bin/env bash
# Exercise real protocol and listener-broker changes on both native runners.
set -euo pipefail
[[ $GITHUB_ACTIONS == true && $RUNNER_ENVIRONMENT == github-hosted ]]
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
case "$ARCH" in
    amd64) digest=1628269ef93ddda01d0a4c28f10d0027478dfb242bfcc57b8bdcd823a90298f7 ;;
    arm64) digest=4521489551b73c8b2088538b06185f969f6f47d08704db2906d0c6e0b47f57e6 ;;
    *) exit 1 ;;
esac
curl --retry 3 -fsSL "https://github.com/tako-sh/roka/releases/download/v0.2.0/roka-v0.2.0-linux-$ARCH.tar.gz" -o "$work/previous.tar.gz"
echo "$digest  $work/previous.tar.gz" | sha256sum -c
tar -xzf "$work/previous.tar.gz" --strip-components=1 -C "$work"
bash benchmarks/setup.sh --runtime-only "$work/roka"
export PATH="$HOME/.local/bin:/usr/local/libexec/roka/userns:$PATH"
export XDG_RUNTIME_DIR="/run/user/$(id -u)"
export DBUS_SESSION_BUS_ADDRESS="unix:path=$XDG_RUNTIME_DIR/bus"
test "$(roka --version)" = 'roka 0.2.0'
mkdir "$work/probe"
gcc -Os -static -s -o "$work/probe/probe" benchmarks/probe.c
printf 'FROM scratch\nCOPY probe /probe\nCMD ["/probe"]\n' >"$work/probe/Dockerfile"
image=localhost/roka-upgrade:test
roka build "$work/probe" -t "$image"
id=$(roka run -d --name previous "$image" /probe hold)
pid() { systemctl --user show "roka-runtime-$1.service" -p MainPID --value; }
anchor=$(pid anchor)
network=$(pid network)

# UDP fields cannot be decoded by protocol 3. Reject before sending a launch.
if engine/roka run --rm -p 19053:53/udp "$image" >"$work/error" 2>&1; then exit 1; fi
grep -F 'Incompatible runtime' "$work/error"
engine/roka system install
test "$(pid anchor)" = "$anchor"
test "$(pid network)" != "$network"
test "$(roka inspect previous | jq -er 'select(.running) | .id')" = "$id"
roka exec previous /probe | grep -Eq '^[0-9]+$'
if "$work/roka" run --rm "$image" >"$work/error" 2>&1; then exit 1; fi
grep -F 'Incompatible launch protocol' "$work/error"
# The old broker accepts TCP but cannot reserve UDP sockets.
roka run --rm -p 19053:53/udp "$image" | grep -Eq '^[0-9]+$'
roka stop -t 1 previous
roka rm previous
roka image rm "$image"
