#!/usr/bin/env bash
# Run on a Linux host with an installed Roka runtime and registry access.
set -euo pipefail
apps=(python node nginx go rust)
if [[ $# == 0 ]]; then
    roka doctor
    summary=${GITHUB_STEP_SUMMARY:-/dev/null}
    printf '### Application builds on %s\n\n| Fixture | Build, rebuild and HTTP |\n| --- | --- |\n' "$(uname -m)" >> "$summary"
    failed=0
    for app in "${apps[@]}"; do
        echo "Testing $app"
        # Isolate failures so one unavailable base image doesn't skip other apps.
        if bash "$0" "$app"; then
            result=Passed
        else
            result=Failed
            failed=1
        fi
        printf '| %s | %s |\n' "$app" "$result" >> "$summary"
    done
    exit "$failed"
fi

app=$1
case "$app" in
    nginx) port=80 ;;
    python|node|go|rust) port=8080 ;;
    *) echo "Expected one of ${apps[*]}" >&2; exit 2 ;;
esac
context="$(dirname "$0")/compatibility/$app"
image="localhost/roka-compat-$app:test"
build=(roka build "$context" --network none --capture-output -t "$image")
first=$("${build[@]}" --pull)
second=$("${build[@]}")
if [[ -z $first || $first != "$second" ]]; then
    echo "$app image changed on rebuild ($first to $second)" >&2
    exit 1
fi

name="compat-$app-$$"
host_port=${ROKA_COMPAT_PORT:-18090}
expected="hello-$app"
roka run -d --name "$name" -e MESSAGE="$expected" -p "$host_port:$port" "$image"
cleanup() {
    if [[ $? != 0 ]]; then roka logs "$name" || true; fi
    roka stop -t 1 "$name"
    roka rm "$name"
}
trap cleanup EXIT
# The forwarding socket can accept and reset a connection while the app is
# starting. Retry this idempotent GET until the application answers.
body=$(curl --noproxy '*' -fsS --retry 10 --retry-delay 1 --retry-all-errors \
    --retry-max-time 15 --max-time 5 "http://127.0.0.1:$host_port/")
if [[ $body != "$expected" ]]; then
    echo "Unexpected $app response: $body" >&2
    exit 1
fi
echo "$app passed ($first)"
