#!/usr/bin/env bash
# Run against the packaged engine on an isolated GitHub-hosted Ubuntu VM.
set -euo pipefail
[[ $GITHUB_ACTIONS = true && $RUNNER_ENVIRONMENT = github-hosted ]]
umask 077
work=$(mktemp -d)
cd "$work"

# Extract the distribution binary without installing a system service.
apt-get -o Acquire::Retries=3 download docker-registry
dpkg-deb -x docker-registry_*.deb registry
address=127.0.0.1:15443
openssl req -x509 -newkey rsa:2048 -nodes -days 1 -subj /CN=127.0.0.1 \
    -addext subjectAltName=IP:127.0.0.1 -keyout key.pem -out cert.pem 2>/dev/null
password=$(openssl rand -hex 24)
printf '%s\n' "$password" | htpasswd -i -B -c users test
cat > registry.yml <<EOF
version: 0.1
storage:
  filesystem:
    rootdirectory: $work/store
http:
  addr: $address
  tls:
    certificate: $work/cert.pem
    key: $work/key.pem
auth:
  htpasswd:
    realm: test
    path: $work/users
EOF
registry/usr/bin/docker-registry serve registry.yml >registry.log 2>&1 &
server=$!
cleanup() {
    kill "$server" 2>/dev/null || true
    wait "$server" 2>/dev/null || true
    if [[ -n ${dropin:-} ]]; then
        rm -f "$dropin"
        systemctl --user daemon-reload
        systemctl --user restart roka-runtime.service
    fi
    rm -rf "$work"
}
trap cleanup EXIT
code=$(curl --noproxy '*' --cacert cert.pem --retry-connrefused --retry 8 --retry-delay 1 \
    -sS -o /dev/null -w '%{http_code}' "https://$address/v2/")
test "$code" = 401

# Limit the test CA and credential file to the runtime and its skopeo units.
printf '{"auths":{}}\n' >auth.json
units="$XDG_RUNTIME_DIR/systemd/user/roka-runtime.service.d"
mkdir -p "$units"
dropin=$(mktemp "$units/registry-XXXXXX.conf")
printf '[Service]\nEnvironment=SSL_CERT_FILE=%s/cert.pem REGISTRY_AUTH_FILE=%s/auth.json\n' \
    "$work" "$work" >"$dropin"
systemctl --user daemon-reload
systemctl --user restart roka-runtime.service

mkdir context
cp "$(command -v busybox)" context/busybox
printf 'FROM scratch\nCOPY busybox /busybox\nCMD ["/busybox", "echo", "registry-ok"]\n' >context/Dockerfile
local_image=localhost/registry-test:local
repo="$address/team/app"
id=$(roka build context -t "$local_image")
digest=$(roka image inspect "$id" | jq -er .Digest)
if roka push "$local_image" "$repo:test" 2>error; then
    echo "Registry accepted an unauthenticated push" >&2
    exit 1
fi
printf 'test:%s' "$password" | jq -Rs --arg host "$address" '{auths:{($host):{auth:@base64}}}' >auth.json
unset password
test "$(roka push "$local_image" "$repo:test")" = "$digest"

# Remove the local object to force a fresh registry transfer by digest.
roka image rm "$local_image"
roka image rm "$id"
test "$(roka pull "$repo@$digest")" = "$id"
test "$(roka image inspect "$repo@$digest" | jq -er .Digest)" = "$digest"
test "$(roka run --rm "$repo@$digest")" = registry-ok
