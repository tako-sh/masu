#!/usr/bin/env bash
# Exercise the public archive installer on each native Linux runner. Reuse the
# tested binaries until there is a previous release for cross-version tests.
set -euo pipefail
[[ $GITHUB_ACTIONS == true && $RUNNER_ENVIRONMENT == github-hosted ]]
test "$(command -v roka)" = "$HOME/.local/bin/roka"
systemctl --user is-enabled roka-runtime.service
anchor=$(systemctl --user show roka-runtime-anchor.service -p MainPID --value)
id=$(roka run -d --name upgrade localhost/roka-probe:test /probe hold)
check_live() {
    test "$(systemctl --user show roka-runtime-anchor.service -p MainPID --value)" = "$anchor"
    test "$(roka inspect upgrade | jq -er 'select(.running) | .id')" = "$id"
    roka exec upgrade /probe | grep -Eq '^[0-9]+$'
    roka doctor
}

# All packaged commands and embedded units move together on reinstall.
prior=$(readlink -f "$HOME/.local/bin/roka")
# A regular Debian login omits /usr/sbin, where nftables installs nft.
PATH=/usr/bin:/bin engine/roka system install
next=$(readlink -f "$HOME/.local/bin/roka")
test "$prior" != "$next"
for name in roka roka-run roka-runtime roka-docker; do
    cmp "engine/$name" "$HOME/.local/bin/$name"
done
check_live

# Hide tools from the installer's doctor only. The user manager runs the
# real new supervisor before the failure and restarts the prior one after it.
work=$(mktemp -d)
# Give the candidate one start. Rollback must be able to start the old
# supervisor immediately even if this consumes the entire start budget.
dir="$XDG_RUNTIME_DIR/systemd/user/roka-runtime.service.d"
mkdir -p "$dir"
limit=$(mktemp "$dir/limit-XXXXXX.conf")
cleanup() {
    rm -f "$limit"
    systemctl --user daemon-reload
    rm -rf "$work"
}
trap cleanup EXIT
printf '[Unit]\nStartLimitIntervalSec=60\nStartLimitBurst=1\n' >"$limit"
ln -s "$(command -v systemctl)" "$work/systemctl"
if PATH="$work" engine/roka system install >"$work/log" 2>&1; then
    echo 'Installation unexpectedly passed with missing helpers' >&2
    exit 1
fi
cat "$work/log"
grep -Eq '^FAIL +Tools ' "$work/log"
grep -Eq '^ok +Supervisor ' "$work/log"
grep -q 'restored the previous release' "$work/log"
test "$(readlink -f "$HOME/.local/bin/roka")" = "$next"
check_live
roka stop -t 1 upgrade
roka rm upgrade
