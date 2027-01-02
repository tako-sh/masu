# Docker context for Roka

Use the Docker CLI or an SDK with Roka’s rootless supervisor. The adapter listens on a private Unix socket only while you run it. Installing Roka leaves your Docker settings unchanged.

On Linux, start `roka-docker serve`. On [macOS](../../macos/README.md), start `roka machine docker`. In another terminal, create the context once.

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

Keep the socket private. Anyone with access can manage all containers and images on this Roka supervisor, including containers started by `roka run`, native Compose and Rust applications. Docker Desktop and OrbStack keep their own inventories.

## Compatibility

The adapter implements part of the Docker Engine API through v1.48. It supports image pull, list, inspect, tag and removal, container lifecycle, logs, exec, health, port publishing, named bridge networks with aliases and named volumes. Registry pulls use Roka’s credentials. Keep the adapter running through completion of `--rm` jobs.

Ports bind to loopback. Linux directory mounts require [runtime grants](../../systemd/README.md#host-access-for-embedded-services). The Mac socket accepts TCP ports from 1024 and named volumes. Use native Roka for Mac directory mounts.

Run `compose down` before applying changed services. Replacement by rename, BuildKit, interactive `run -it`, privileged containers, host networking, event streams, file copy, custom drivers and in-container Docker sockets are outside this subset.
