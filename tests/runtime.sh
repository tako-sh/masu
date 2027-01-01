#!/usr/bin/env bash
# Use the release archive installed by benchmarks/setup.sh on a fresh runner.
set -euo pipefail
[[ $GITHUB_ACTIONS = true && $RUNNER_ENVIRONMENT = github-hosted ]]
roka doctor
work=$(mktemp -d)
probe=localhost/roka-probe:test
client=localhost/roka-build:test
mkdir "$work/probe" "$work/client"
gcc -Os -static -s -o "$work/probe/probe" benchmarks/probe.c
printf 'FROM scratch\nCOPY probe /probe\nCMD ["/probe"]\n' > "$work/probe/Dockerfile"
cp "$(command -v busybox)" "$work/client/busybox"
printf 'FROM scratch\nCOPY busybox /bin/busybox\n' > "$work/client/Dockerfile"
roka build "$work/probe" -t "$probe"
roka build "$work/client" -t "$client"
roka run --rm "$probe" | grep -Eq '^[0-9]+$'

# Round-trip an admitted image through a local archive. Remove both the
# tag and the underlying object so a warm store cannot mask a broken export.
archive="$work/roundtrip.tar"
roka save "$client" -o "$archive"
client_id=$(roka images --json | jq -er --arg tag "$client" '.[] | select(.tags | index($tag)) | .id')
roka tag "$client" localhost/roundtrip:alias
roka image rm "$client"
roka image inspect localhost/roundtrip:alias | jq -e --arg id "${client_id#sha256:}" '.Id == $id'
if roka image rm "$client_id"; then exit 1; fi
roka image rm localhost/roundtrip:alias
roka image rm "$client_id"
if roka image inspect "$client_id"; then exit 1; fi
test "$(roka load -i "$archive" -t "$client")" = "$client_id"
test "$(roka run --rm "$client" /bin/busybox echo ok)" = ok

# Exercise the installed builder under a different executable name. A RUN
# with non-root IDs must use the opted-in host with subordinate mappings.
cp "$(command -v roka)" "$work/build-host"
mkdir "$work/mapped"
cp "$work/client/busybox" "$work/mapped/"
touch "$work/mapped/result"
cat > "$work/mapped/Dockerfile" <<'EOF'
FROM scratch
COPY busybox /bin/busybox
COPY --chown=1000:1000 result /result
USER 1000:1000
SHELL ["/bin/busybox", "sh", "-ec"]
RUN --mount=type=secret,target=/token,env=TOKEN,required,uid=1000,gid=1000 \
    --mount=type=secret,id=key,env=KEY,required \
    --mount=type=tmpfs,target=/scratch,size=1MiB \
    test "$TOKEN" = from-file && test "$TOKEN" = "$(/bin/busybox cat /token)" && \
    test "$KEY" = from-env && \
    test "$(/bin/busybox stat -c '%u:%g:%a' /token)" = 1000:1000:400 && \
    test ! -e /run/secrets/key && echo transient > /scratch/value
RUN test -z "$TOKEN$KEY" && test ! -e /token && test ! -e /scratch/value && /bin/busybox id -u > /result
EOF
mapped=localhost/roka-mapped:test
printf from-file > "$work/token"
ROKA_TEST_KEY=from-env "$work/build-host" build "$work/mapped" -t "$mapped" \
    --secret "id=token,src=$work/token" --secret id=key,env=ROKA_TEST_KEY
test "$(roka run --rm "$mapped" /bin/busybox cat /result)" = 1000
test "$(roka run --rm "$mapped" /bin/busybox stat -c '%u:%g' /result)" = 1000:1000

# Compose resolves host secrets and uses the same native secret mounts.
cat > "$work/secret.yaml" <<'COMPOSE'
services:
  check:
    image: localhost/compose-secret:test
    build:
      context: ./mapped
      no_cache: true
      secrets: [token, {source: session, target: key}]
secrets:
  token: {file: ./token}
  session: {environment: ROKA_TEST_KEY}
COMPOSE
ROKA_TEST_KEY=from-env roka compose -p secrets -f "$work/secret.yaml" build check
test "$(roka run --rm localhost/compose-secret:test /bin/busybox cat /result)" = 1000

# Verify a cached export and repair a same-size corrupted public layer.
layout="$work/oci"
export_image() {
    roka build "$work/client" --oci "$layout" "$@"
}
config=$(export_image)
manifest=$(jq -er '.manifests[0].digest' "$layout/index.json")
blobs="$layout/blobs/sha256"
layer=$(jq -er '.layers[0].digest' "$blobs/${manifest#sha256:}")
file="$blobs/${layer#sha256:}"
size=$(stat -c %s "$file")
truncate -s 0 "$file"
truncate -s "$size" "$file"
test "$(export_image)" = "$config"
for digest in "$manifest" "$config" "$layer"; do
    hash=${digest#sha256:}
    printf '%s  %s\n' "$hash" "$blobs/$hash" | sha256sum -c -
done
touch -r "$work/client/busybox" "$work/stamp"
printf 'edited' | dd of="$work/client/busybox" conv=notrunc status=none
touch -r "$work/stamp" "$work/client/busybox"
edited=$(export_image)
test "$edited" != "$config"
test "$(export_image --no-cache)" = "$edited"

# Drop a private store's budget on a hit. The exported image must survive
# eviction and a subsequent cold build must reproduce it.
store="$work/pressure"
test "$(export_image --store "$store")" = "$edited"
test -n "$(find "$store/blobs/sha256" -type f -print -quit)"
sha256sum "$layout/index.json" "$blobs"/* > "$work/export.sha256"
test "$(ROKA_BUILDER_CACHE_MAX_BYTES=0 export_image --store "$store")" = "$edited"
test -z "$(find "$store/blobs/sha256" "$store/steps" -type f -print -quit)"
sha256sum -c "$work/export.sha256"
test "$(export_image --store "$store")" = "$edited"
# Subsequent Compose builds need a runnable binary after the cache test.
cp "$(command -v busybox)" "$work/client/busybox"

# Guarded removal cannot stop a live process or make its name available.
roka run -d --name held "$probe" /probe hold
roka ps | grep -Eq ' held +running '
roka image prune | grep -F 'Dry run.'
if roka rm held 2>"$work/error"; then exit 1; fi
grep -q 'stop the container' "$work/error"
roka exec held /probe | grep -Eq '^[0-9]+$'
roka stop -t 1 held
roka ps -a | grep -Eq ' held +exited '
if roka ps | grep -Eq ' held '; then exit 1; fi
roka start held
roka exec held /probe | grep -Eq '^[0-9]+$'
roka stop -t 1 held
roka rm held

# This test requires a clean network inventory to detect orphaned links.
bash benchmarks/network.sh

# A volume outlives each task. Even a stopped task holds its mount reservation.
printf 'VALUE=from-file\n' > "$work/env"
roka run --name records --env-file "$work/env" -v records:/data -w /data \
    --entrypoint /bin/busybox "$client" sh -c 'echo first; echo "$VALUE" > saved; echo last'
test "$(roka logs --tail 1 --follow records)" = last
roka ps -a --json | jq -e 'any(.[]; .name == "records" and .state == "exited")'
roka volume ls --json | jq -e 'index("records") != null'
if roka volume rm records; then exit 1; fi
roka rm records
roka system df --json | jq -e '.volumes >= 1 and .builder.allocated_bytes > 0 and .images.count > 0'
roka system prune --builder
roka system prune --builder --apply
roka image inspect "$client" >/dev/null
test "$(roka run --rm -v records:/data:ro "$client" /bin/busybox cat /data/saved)" = from-file
roka volume rm records
roka volume ls --json | jq -e 'index("records") == null'

# Verify actual DNS and application traffic on a shared bridge without
# publishing the server on a host port.
mkdir "$work/server"
cp "$work/client/busybox" "$work/server/"
# A buffered write can be charged to a kernel writeback worker. Bypass
# the page cache so the device request originates in this task's cgroup.
gcc -Os -static -s -Wall -Werror -o "$work/server/write" -x c - <<'C'
#define _GNU_SOURCE
#include <fcntl.h>
#include <stdio.h>
#include <unistd.h>
int main(void) {
    static char payload[524288] __attribute__((aligned(65536))) = {1};
    int fd = open("/data/payload", O_WRONLY | O_CREAT | O_TRUNC | O_DIRECT, 0644);
    if (fd < 0 || write(fd, payload, sizeof(payload)) != sizeof(payload) || close(fd)) {
        perror("write payload");
        return 1;
    }
    return 0;
}
C
cat > "$work/server/Dockerfile" <<'EOF'
FROM scratch
COPY busybox /bin/busybox
COPY write /write
HEALTHCHECK --interval=60.0s --start-interval=500µs CMD ["/bin/busybox", "wget", "-qO-", "http://127.0.0.1:8080/"]
EOF
server=$(roka build "$work/server")
wait_greeting() {
    local deadline=$((SECONDS + 20))
    until roka health greeting | jq -e '.health == "healthy"' >/dev/null; do
        if (( SECONDS >= deadline )); then roka health greeting; return 1; fi
        sleep .25
    done
}
roka run -d --name greeting --hostname greeting-1 --network services --network-alias hello -v served:/data "$server" \
    /bin/busybox sh -c 'echo welcome > /data/index.html; exec /bin/busybox httpd -f -p 8080 -h /data'
wait_greeting
# Identical aliases on disjoint networks must resolve to the right container.
roka run -d --name elsewhere --network isolated --network-alias hello "$client" \
    /bin/busybox sh -c 'echo isolated > /index.html; exec /bin/busybox httpd -f -p 8080 -h /'
test "$(roka run --rm --network isolated "$client" /bin/busybox wget -T 5 -qO- http://hello:8080/)" = isolated
test "$(roka run --rm --network services "$client" /bin/busybox wget -T 5 -qO- http://hello:8080/)" = welcome
roka stop -t 1 elsewhere
roka rm elsewhere
test "$(roka exec greeting /bin/busybox hostname)" = greeting-1
test "$(roka run --rm --network services "$client" /bin/busybox wget -T 5 -qO- http://hello:8080/)" = welcome

# Exercise real block I/O and make the traffic larger than link setup noise.
roka exec greeting /write
roka run --rm --network services "$client" /bin/busybox wget -T 5 -qO /dev/null http://hello:8080/payload
for _ in {1..50}; do
    roka stats greeting > "$work/before.json"
    if jq -e '.[] | .write_bytes > 0' "$work/before.json" >/dev/null; then break; fi
    sleep .1
done
cat "$work/before.json"
anchor=$(systemctl --user show roka-runtime-anchor.service -p ControlGroup --value)
scope="/sys/fs/cgroup$anchor/roka-$(jq -er 'keys[0]' "$work/before.json").scope"
cat "/sys/fs/cgroup$anchor"/cgroup.{controllers,subtree_control}
cat "$scope/io.stat"
jq -e '.[] | .write_bytes >= 524288 and .read_bytes != null and .tx_bytes >= 524288 and .rx_bytes > 0' "$work/before.json"
roka stop -t 1 greeting
roka start greeting
wait_greeting
# Adopting a live task must keep its original baseline.
systemctl --user restart roka-runtime.service
wait_greeting
roka stats greeting > "$work/after.json"
cat "$scope/io.stat" "$work/after.json"
jq -e --slurpfile before "$work/before.json" '
    to_entries[] | $before[0][.key] as $old | .value |
    .restart_count == ($old.restart_count + 1) and
    .read_bytes != null and .write_bytes != null and .write_bytes < $old.write_bytes and
    .tx_bytes != null and .tx_bytes < $old.tx_bytes and .rx_bytes != null' "$work/after.json"
roka run --rm --network services "$client" /bin/busybox wget -T 5 -qO /dev/null http://hello:8080/payload
roka stats greeting | jq -e '.[] | .tx_bytes >= 524288 and .rx_bytes > 0'
timeout 20 roka events greeting > "$work/events.jsonl" &
watcher=$!
for _ in {1..100}; do
    if test -s "$work/events.jsonl"; then break; fi
    sleep 0.05
done
test -s "$work/events.jsonl"
roka stop -t 1 greeting
if roka volume backup served -o "$work/in-use.tar"; then exit 1; fi
roka rm greeting
roka volume backup served -o "$work/served.tar"
roka volume restore copy -i "$work/served.tar"
if roka volume restore copy -i "$work/served.tar"; then exit 1; fi
test "$(roka run --rm -v copy:/data:ro "$client" /bin/busybox cat /data/index.html)" = welcome
roka volume rm copy
roka volume rm served
wait "$watcher"
jq -se 'map(.kind) == ["snapshot","stopping","exited","removed"] and
    (map(.status.id) | unique | length) == 1' "$work/events.jsonl"

# Dynamic UDP publication must survive a supervisor restart and preserve datagrams.
mkdir "$work/udp"
gcc -Os -static -s -x c -o "$work/udp/echo" - <<'C'
#include <arpa/inet.h>
#include <sys/socket.h>
int main(void) {
    int fd = socket(AF_INET, SOCK_DGRAM, 0);
    struct sockaddr_in addr = {.sin_family = AF_INET, .sin_port = htons(9000)};
    if (bind(fd, (void *)&addr, sizeof addr) < 0) return 1;
    for (;;) {
        char data[512];
        socklen_t len = sizeof addr;
        ssize_t n = recvfrom(fd, data, sizeof data, 0, (void *)&addr, &len);
        if (n < 0 || sendto(fd, data, n, 0, (void *)&addr, len) != n) return 2;
    }
}
C
printf 'FROM scratch\nCOPY echo /echo\nCMD ["/echo"]\n' >"$work/udp/Dockerfile"
cat > "$work/udp.yaml" <<'COMPOSE'
services:
  echo:
    build: ./udp
    ports: ["9000/udp"]
COMPOSE
udp=(roka compose -f "$work/udp.yaml" -p datagrams)
"${udp[@]}" up -d --build
endpoint=$("${udp[@]}" port --protocol udp echo 9000)
if "${udp[@]}" port echo 9000; then exit 1; fi
udp_echo() {
    python3 - "$endpoint" <<'PY'
import socket, sys
ip, port = sys.argv[1].split(":")
assert ip == "127.0.0.1"
with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as client:
    client.settimeout(0.25)
    for _ in range(40):
        client.sendto(b"test", (ip, int(port)))
        try:
            assert client.recvfrom(128) == (b"test", (ip, int(port)))
            break
        except TimeoutError:
            pass
    else:
        raise RuntimeError("no UDP echo")
PY
}
udp_echo
systemctl --user restart roka-runtime.service
test "$("${udp[@]}" port --protocol udp echo 9000)" = "$endpoint"
udp_echo
"${udp[@]}" down

# An ordinary Compose file, three local builds, DNS, readiness,
# published TCP and persistent data. No registry or Docker daemon required.
cat > "$work/compose.yaml" <<'COMPOSE'
services:
  web:
    build: ./client
    command: [/bin/busybox, httpd, -f, -p, "8080", -h, /data]
    ports: ["8080"]
    depends_on:
      init: {condition: service_completed_successfully}
    healthcheck:
      test: [CMD, /bin/busybox, wget, -qO-, http://127.0.0.1:8080/]
      # The default 30s interval must not exhaust the 30s wait budget.
    volumes: [pages:/data]
    x-routing: {host: example.test}
  init:
    build: ./client
    command: [/bin/busybox, sh, -ec, 'if ! test -s /data/index.html; then echo welcome > /data/index.html; fi']
    volumes: [pages:/data]
  reader:
    build:
      context: ./client
      additional_contexts:
        base: service:init
      dockerfile_inline: |
        FROM base
        COPY --from=base /bin/busybox /check
    command: [/bin/busybox, sleep, "300"]
    depends_on:
      web: {condition: service_healthy}
volumes:
  pages:
COMPOSE
stack=(roka compose -p roka-test -f "$work/compose.yaml")
"${stack[@]}" up -d --build --wait --wait-timeout 30
addr=$("${stack[@]}" port web 8080)
test "$(curl --noproxy '*' -fsS "http://$addr/")" = welcome
test "$("${stack[@]}" exec -T reader /bin/busybox wget -T 5 -qO- http://web:8080/)" = welcome
web_id=$("${stack[@]}" ps -q web)
init_id=$("${stack[@]}" ps -a -q init)
test -n "$init_id"
test -n "$web_id"
roka health "$web_id" | jq -e --arg id "$web_id" '.id == $id and .state == "running" and .health == "healthy"'
roka stats "$web_id" | jq -e --arg id "$web_id" '.[$id] | .cpu_usage_micros != null and .memory_bytes > 0'
"${stack[@]}" up -d --no-build --wait --wait-timeout 30
test "$("${stack[@]}" ps -q web)" = "$web_id"
test "$("${stack[@]}" ps -a -q init)" = "$init_id"
"${stack[@]}" exec -T web /bin/busybox sh -ec 'echo preserved > /data/index.html'
"${stack[@]}" down
"${stack[@]}" up -d --no-build --wait --wait-timeout 30
test "$("${stack[@]}" exec -T web /bin/busybox cat /data/index.html)" = preserved
"${stack[@]}" down -v

# Kill the client while the app is live. Recovery must retain auto-removal
# even when Stop cancels the normal restart monitor.
roka run --rm --name abandoned "$probe" /probe hold &
cli=$!
for _ in {1..100}; do
    if roka inspect abandoned > "$work/inspect" 2>/dev/null && jq -e '.running' "$work/inspect"; then break; fi
    sleep .1
done
id=$(jq -er 'select(.running) | .id' "$work/inspect")
kill -KILL "$cli"
wait "$cli" || test "$?" -eq 137
systemctl --user restart roka-runtime.service
roka exec abandoned /probe | grep -Eq '^[0-9]+$'
roka stop -t 1 abandoned
if roka start abandoned 2>"$work/error"; then exit 1; fi
grep -q 'cannot restart an auto-remove container' "$work/error"

# Replace the supervisor again with the exited task awaiting collection.
systemctl --user restart roka-runtime.service
for _ in {1..90}; do
    if [[ ! -d "$XDG_RUNTIME_DIR/roka-oci/tasks/$id" ]]; then break; fi
    sleep 1
done
test ! -d "$XDG_RUNTIME_DIR/roka-oci/tasks/$id"
test ! -d "$HOME/.local/share/roka-runtime/logs/$id"
test ! -d "$HOME/.local/share/roka-runtime/writable/$id"
roka run --rm --name abandoned "$probe" | grep -Eq '^[0-9]+$'

bash tests/exec.sh
bash tests/limits.sh

# Force an outage while two containers complete.
bash tests/reliability.sh --recovery-only
