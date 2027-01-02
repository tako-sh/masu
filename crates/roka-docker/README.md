# Docker context for Roka

Roka ships a small Docker Engine API adapter, so you can point the Docker CLI or an SDK at Roka's rootless supervisor. It listens on a private Unix socket only while the adapter process runs. Installing Roka never touches your Docker settings.

On Linux, start `roka-docker serve`. On [macOS](../../macos/README.md), start `roka machine docker`. Then create the context once from another terminal:

```sh
# Linux
docker context create roka --docker "host=unix://$(roka-docker socket)"

# macOS
docker context create roka --docker "host=unix://$HOME/.roka/docker.sock"
```

Select it per command. For Compose, use a project with prebuilt images.

```sh
docker --context roka ps -a
docker --context roka run --rm alpine echo hello
docker --context roka compose up --no-build --wait
docker --context roka compose ps
docker --context roka compose down
```

For an SDK, set `DOCKER_HOST` to the context endpoint. The [Linux smoke test](../../tests/docker.sh) exercises Python Testcontainers with `TESTCONTAINERS_RYUK_DISABLED=true` and context-manager cleanup.

Keep the socket private. Anyone who can open it controls every container and image on that Roka supervisor, including containers started with `roka run`, native Compose, or the Rust libraries. Docker Desktop and OrbStack keep their own inventories.

## Compatibility

The adapter implements part of the Docker Engine API through v1.48: image pull, list, inspect, tag, and removal; container lifecycle, logs, exec, health checks, port publishing; named bridge networks with aliases; and named volumes. Registry pulls use Roka's credentials. Leave the adapter running until `--rm` jobs finish.

Ports bind to loopback. On Linux, directory mounts need [runtime grants](../../systemd/README.md#host-access-for-embedded-services). The Mac socket accepts TCP ports from 1024 upward and named volumes. Use native Roka for directory mounts on macOS.

Run `compose down` before applying changed services. Outside this subset: replacement by rename, BuildKit, interactive `run -it`, privileged containers, host networking, event streams, file copy, custom drivers, and in-container Docker sockets.