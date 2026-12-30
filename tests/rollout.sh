#!/usr/bin/env bash
# Run after tests/runtime.sh on a fresh runner with the packaged engine.
set -euo pipefail
[[ ${GITHUB_ACTIONS:-} == true && ${RUNNER_ENVIRONMENT:-} == github-hosted ]]
work=$(mktemp -d)
tag=localhost/rollout:current
token=$(openssl rand -hex 12)
cleanup() {
    if [[ $? != 0 ]]; then
        for name in rollout migrate; do
            roka logs --tail 20 "$name" >&2 || true
            roka stop -t 1 "$name" || true
            roka rm "$name" || true
        done
        roka volume rm records || true
        roka image rm "$tag" || true
        for id in "${first:-}" "${second:-}"; do
            if [[ -n $id ]]; then roka image rm "$id" || true; fi
        done
    fi
    rm -rf "$work"
}
trap cleanup EXIT

cp "$(command -v busybox)" "$work/busybox"
cat >"$work/Dockerfile" <<'EOF'
FROM scratch
COPY busybox /bin/busybox
COPY revision serve /
CMD ["/bin/busybox", "sh", "-e", "/serve"]
EOF
cat >"$work/serve" <<'EOF'
read -r revision </revision
/bin/busybox mkdir /www
printf '%s:' "$revision" >/www/index.html
/bin/busybox cat /data/record >>/www/index.html
exec /bin/busybox httpd -f -p 8080 -h /www
EOF

serve() {
    roka run -d --name rollout -p 18120:8080 -v records:/data:ro "$1"
    roka inspect rollout | jq -e --arg id "$1" '.running and .image == $id' >/dev/null
}
check() {
    local body
    body=$(curl -fsS --retry 5 --retry-delay 1 --retry-all-errors --max-time 2 http://127.0.0.1:18120/)
    test "$body" = "$1"
}
retire() {
    roka stop -t 1 rollout
    roka rm rollout
}
job() {
    roka run --job --name migrate -v records:/data "$1" /bin/busybox "${@:2}"
}
outcome() {
    roka inspect migrate | jq -e --argjson code "$1" '.state == "exited" and .exit_code == $code' >/dev/null
    roka rm migrate
}

echo v1 >"$work/revision"
first=$(roka build "$work" -t "$tag")
[[ $first =~ ^sha256:[0-9a-f]{64}$ ]]
# Expand parameters inside the job's shell.
# shellcheck disable=SC2016
job "$first" sh -ec 'echo "$1" >/data/record' init "$token"
outcome 0
serve "$first"
check "v1:$token"

# Move the tag while v1 is serving. Fail after staging a backwards-compatible
# migration. Starting the recorded job again must not append a second row.
echo v2 >"$work/revision"
second=$(roka build "$work" -t "$tag")
[[ $second =~ ^sha256:[0-9a-f]{64}$ && $first != "$second" ]]
status=0
# shellcheck disable=SC2016
job "$second" sh -ec 'read -r row </data/record; echo "$row:migrated" >>/data/next; exit 42' || status=$?
test "$status" = 42
roka start migrate
outcome 42
check "v1:$token"
test "$(roka exec rollout /bin/busybox cat /data/record)" = "$token"

# Resume explicitly, switch the service, then roll back by immutable ID.
job "$second" mv /data/next /data/record
outcome 0
retire
serve "$second"
check "v2:$token:migrated"
retire
roka image inspect "$tag" | jq -e --arg id "${second#sha256:}" '.Id == $id' >/dev/null
serve "$first"
check "v1:$token:migrated"
retire
roka volume rm records
roka image rm "$tag"
roka image rm "$second"
roka image rm "$first"
echo "Migration recovery, replacement and rollback preserved the record"
