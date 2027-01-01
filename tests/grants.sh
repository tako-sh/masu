#!/usr/bin/env bash
# Exercise one explicit read-only directory grant on a disposable runner.
set -euo pipefail
[[ ${GITHUB_ACTIONS:-} == true && ${RUNNER_ENVIRONMENT:-} == github-hosted ]]
work=$(mktemp -d)
mkdir "$work/src"
echo hello >"$work/src/message"
image=localhost/roka-build:test
bind="$work/src:/data"
refused() {
    if roka run --rm -v "$1" "$image" /bin/busybox true 2>"$work/err"; then
        echo "Unexpected bind permission for $1" >&2
        exit 1
    fi
    grep -q ROKA_BIND_RULES "$work/err"
}
refused "$bind:ro"

dir="$XDG_RUNTIME_DIR/systemd/user/roka-runtime.service.d"
mkdir -p "$dir"
file=$(mktemp "$dir/grant-XXXXXX.conf")
cleanup() {
    rm -f "$file"
    systemctl --user daemon-reload
    systemctl --user restart roka-runtime.service
    rm -rf "$work"
}
trap cleanup EXIT
cat >"$file" <<EOF
[Service]
Environment=ROKA_HOST_GATEWAY=192.0.2.10
Environment='ROKA_BIND_RULES=[{"source":"$work/src","target":"/data"}]'
EOF
systemctl --user daemon-reload
systemctl --user restart roka-runtime.service
roka run --rm "$image" /bin/busybox cat /etc/hosts | grep -Fx '192.0.2.10 host.docker.internal'
refused "$bind:rw"
refused "$work/src:/other:ro"
test "$(roka run --rm -v "$bind:ro" "$image" /bin/busybox cat /data/message)" = hello
if roka run --rm -v "$bind:ro" "$image" /bin/busybox touch /data/test; then exit 1; fi
test ! -e "$work/src/test"
