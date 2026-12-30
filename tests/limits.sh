#!/usr/bin/env bash
# Run only on a fresh hosted VM with the packaged, delegated user service.
set -euo pipefail
[[ ${GITHUB_ACTIONS:-} == true && ${RUNNER_ENVIRONMENT:-} == github-hosted ]]
anchor=$(systemctl --user show roka-runtime-anchor.service -p ControlGroup --value)
[[ $anchor == /*/roka-runtime-anchor.service && -r /sys/fs/cgroup$anchor/memory.events ]]
supervisor() {
    systemctl --user show roka-runtime.service -p MainPID --value
}
before=$(supervisor)
(( before > 1 ))

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
gcc -Os -static -s -Wall -Wextra -Werror -o "$work/limits" tests/limits.c
printf 'FROM scratch\nCOPY limits /limits\nENTRYPOINT ["/limits"]\n' >"$work/Dockerfile"
image=$(roka build "$work")
limits=(--name roka-limits -m 16m --memory-swap 16m --pids-limit 8 --cpus 0.5)

code=0
timeout -k 5s 30s roka run "${limits[@]}" "$image" oom || code=$?
test "$code" = 137
id=$(roka inspect roka-limits | jq -er 'select(.running == false and .exit_code == 137) | .id')
[[ $id =~ ^[0-9a-f]{64}$ ]]
scope="/sys/fs/cgroup$anchor/roka-$id.scope"
# A signal alone could be an unrelated kill. Require a local kernel event.
grep -qx 'oom_kill 1' "$scope/memory.events.local"
roka rm "$id"
test ! -d "$scope"

next=$(timeout -k 5s 30s roka run --rm "${limits[@]}" "$image")
test "$next" = limits-ok
test "$(supervisor)" = "$before"
roka doctor
