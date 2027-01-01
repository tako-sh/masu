#!/usr/bin/env bash
# Requires the local BusyBox image staged by tests/runtime.sh.
set -euo pipefail
[[ ${GITHUB_ACTIONS:-} == true && ${RUNNER_ENVIRONMENT:-} == github-hosted ]]
work=$(mktemp -d)
export DOCKER_CONFIG="$work/config"
unset DOCKER_CONTEXT DOCKER_HOST DOCKER_API_VERSION
# Some ARM images don't include the clients. Extract the Ubuntu packages
# without installing or starting a Docker daemon.
if ! docker compose version; then
    (
        cd "$work"
        apt-get download docker-compose-v2
        if ! command -v docker; then apt-get download docker.io; fi
        for file in ./*.deb; do dpkg-deb -x "$file" ./tools; done
    )
    export PATH="$work/tools/usr/bin:$PATH"
    mkdir -p "$DOCKER_CONFIG/cli-plugins"
    ln -s "$(find "$work/tools" -type f -name docker-compose -print -quit)" "$DOCKER_CONFIG/cli-plugins/docker-compose"
fi
docker compose version
roka-docker serve &
server=$!
trap 'kill "$server" 2>/dev/null || true; wait "$server" 2>/dev/null || true' EXIT
socket=$(roka-docker socket)
for _ in {1..100}; do
    if [[ -S $socket ]]; then break; fi
    sleep .05
done
test "$(stat -c '%a' "$socket")" = 600
docker context create roka --docker "host=unix://$socket"
export DOCKER_CONTEXT=roka
docker version
image=localhost/roka-build:test
test "$(docker run --pull never --rm "$image" /bin/busybox echo hello)" = hello
if docker create --privileged --pull never "$image" /bin/busybox true; then exit 1; fi
cat >"$work/compose.yaml" <<'COMPOSE'
services:
  web:
    image: localhost/roka-build:test
    pull_policy: never
    command: [/bin/busybox, sh, -ec, 'echo hello > /data/index.html; echo ready; exec /bin/busybox httpd -f -p 8080 -h /data']
    volumes: [data:/data]
    ports: ["8080"]
    stop_grace_period: 1s
    healthcheck:
      test: [CMD, /bin/busybox, wget, -qO-, http://127.0.0.1:8080]
      interval: 1s
      retries: 15
volumes:
  data:
COMPOSE
stack=(docker compose -p rokaapi -f "$work/compose.yaml")
"${stack[@]}" up --no-build --wait --wait-timeout 30
id=$("${stack[@]}" ps -q web)
test -n "$id"
docker inspect "$id" | jq -e '.[0].State.Health.Status == "healthy"'
docker logs "$id" | grep -Fx ready
test "$("${stack[@]}" exec -T web /bin/busybox cat /data/index.html)" = hello
addr=$("${stack[@]}" port web 8080)
test "$(curl --noproxy '*' -fsS "http://$addr/")" = hello
"${stack[@]}" up --no-build --wait --wait-timeout 30
test "$("${stack[@]}" ps -q web)" = "$id"
"${stack[@]}" down -v
if docker volume inspect rokaapi_data; then exit 1; fi
if docker network inspect rokaapi_default; then exit 1; fi

# Exercise a non-CLI Docker SDK client. Ryuk needs an in-container daemon
# socket. Deliberately leave that unavailable and use context-manager cleanup.
python3 -m pip install -q --target "$work/python" testcontainers==4.13.3
export PYTHONPATH="$work/python" DOCKER_HOST="unix://$socket" TESTCONTAINERS_RYUK_DISABLED=true
python3 - <<'PY'
from testcontainers.core.container import DockerContainer

app = DockerContainer("localhost/roka-build:test").with_name("sdk").with_exposed_ports(8080)
with app.with_command(["/bin/busybox", "sleep", "60"]) as service:
    assert service.get_exposed_port(8080) > 0
    status, output = service.exec(["/bin/busybox", "echo", "sdk"])
    assert status == 0 and output == b"sdk\n"
PY
if docker inspect sdk; then exit 1; fi
