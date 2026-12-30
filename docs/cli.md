# Roka CLI

## Build images

See the [Dockerfile support matrix and runnable application tests](compatibility.md).

From a directory with a Dockerfile, build and run your image locally.

```sh
roka build . -t hello
roka run --rm hello
```

Just need the image? Export it without starting the runtime.

```sh
roka build . -t hello --oci ../hello-image
```

Keep exports outside the build context or exclude them in `.dockerignore` so the next `COPY .` skips the previous image.

You can also use `--docker-tar FILE` or `--push REGISTRY/NAME:TAG`. Add `--load` to keep a local copy too.

Roka compresses new layers with zstd by default. For consumers that require gzip, use `--compression gzip` and choose a compatible base image. Roka preserves the original encoding of inherited layers. Both formats share the same uncompressed layer IDs and have separate cache entries.

Use UTF-8 filenames in the build context. A COPY walk reports an unsupported name with its raw bytes escaped. Keep inputs stable during the build. For a directory, wildcard or multiple local sources, Roka can rebuild an edited layer in one source pass by recovering the unchanged beginning of the tar from the previous layer. It verifies those bytes against the current input. If it needs a second read, both reads must agree.

### Dockerfile support

Roka supports multi-stage builds with `FROM`, `ARG`, `ENV`, `WORKDIR`, `RUN`, `COPY` and local `ADD`. It handles image configuration through `CMD`, `ENTRYPOINT`, `SHELL`, `USER`, `LABEL`, `EXPOSE`, `VOLUME`, `STOPSIGNAL`, `HEALTHCHECK` and `ONBUILD`. Each instruction supports a subset of Dockerfile options.

- Use one literal source for `COPY --from` or a `RUN` mount's `from=` option. To parameterize a base, expand an argument in `FROM`, name the stage and copy from that name.
- When several inputs write the same file in one instruction, the last source wins. This includes repeated inputs and local tar archives expanded by `ADD`.
- Use repeatable `--exclude` flags on `COPY` and local `ADD` to filter each source tree independently. For example, `COPY --exclude=**/*.log --exclude=tmp src/ /app/` skips logs and the top-level `tmp` under `src`. The flags apply only to that instruction. They cannot restore files excluded by `.dockerignore`.
- Remote `ADD`, SSH mounts and `COPY --parents` are unsupported. Inline sources and tar archives expanded by `ADD` cannot use `--exclude`.

### Registry credentials

For base images and pushes, the builder reads `$DOCKER_CONFIG/config.json` or `~/.docker/config.json`. It uses the registry's `credHelpers` entry if present, otherwise the default `credsStore`, with saved `auths` as a fallback. Install the corresponding `docker-credential-*` executable on the builder's `PATH`.

| Registry | Example image reference | Credential setup |
| --- | --- | --- |
| Amazon ECR | `123456789012.dkr.ecr.us-east-1.amazonaws.com/team/app:v1` | Configure the `ecr-login` helper for the account and region. |
| GitHub Container Registry | `ghcr.io/org/app:v1` | Use a login for `ghcr.io` with package access. |
| Docker Hub | `docker.io/team/app:v1` | A saved Docker Hub login works with the default registry and its legacy index URL. |
| Google Artifact Registry | `gcr.io/project/app:v1` | Configure the `gcloud` or `gcr` helper for the exact `gcr.io` or regional `*.pkg.dev` host. |

Roka shares authentication across parallel transfers for the same registry and repository permissions. A fresh authentication challenge can refresh expired credentials. The builder retries a transient read once and honors short `Retry-After` delays of up to five seconds.

### Push an image

For a file that can be installed independently of the base filesystem, use `COPY --link` with an explicit destination. For example, this Dockerfile adds a configuration file to an existing service image.

```dockerfile
FROM registry.example.com/team/base:v1
COPY --link config.toml /app/config.toml
```

```sh
roka build . --push registry.example.com/team/service:v2
```

Roka reads the base manifest and config and asks the registry to reuse each base layer. If a layer is missing in the destination repository, Roka tries a server-side mount within the same registry. For different registries or an unavailable mount, Roka verifies and uploads the missing layer. Use `--pull` to refresh a cached base tag.

`COPY --link` builds its destination in an empty layer. It creates parent directories and can replace symlinks. Use ordinary `COPY` to follow destination symlinks or detect existing directories. Instructions that need files from the base, including named `--chown` lookups, can trigger downloads. Adding `--load` or a local export requires a complete local image.

To prevent base layer downloads, add `--remote-only` to a push-only build.

```sh
roka build . --push registry.example.com/team/service:v2 --remote-only --compression gzip
```

Roka can still fetch manifests and image configs and upload new layers. The build fails if any stage needs to read a registry base filesystem or if the destination cannot reuse or mount a base layer. This applies even when the base is cached locally. You cannot combine `--remote-only` with `--load`, `--oci`, `--docker-tar` or `--bundle`.

To publish an OCI index, supply both platforms in one push-only build.

```sh
roka build . --platform linux/amd64,linux/arm64 --push registry.example.com/team/service:v2
```

The base must support each target. For architecture-specific files, declare `ARG TARGETARCH` after `FROM` and copy the corresponding artifact. Any `RUN` commands must be executable on the build host. Roka updates the tag after both builds succeed and prints the published digest to stdout.

## Run containers

Roka pulls missing images on the first run. Ports bind to loopback. Try nginx on `localhost:8080`.

```sh
roka run -d --name web -p 8080:80 nginx:alpine
roka ps
roka logs --tail 20 web
roka exec web nginx -v
roka exec -it web sh
roka stop web
roka rm web
```

Use `roka logs -f --tail 20 web` to follow output until the container exits. The line limit applies separately to stdout and stderr. Use `--tail 0` to watch new writes only.

`roka pull IMAGE` refreshes a tag. Running containers keep their original image. See `roka --help` for the full command list.

Use a named network for service discovery. Each container registers its name and any additional `--network-alias` values. Named volumes persist across container removal and reboot.

```sh
roka run -d --name db --network app -v db-data:/var/lib/postgresql/data \
  --env-file postgres.env --restart unless-stopped postgres:16-alpine
roka run --rm --network app postgres:16-alpine pg_isready -h db
roka ps -a --json
```

Set `POSTGRES_PASSWORD` in a private `postgres.env` file using literal `KEY=VALUE` lines. Later files and then `-e` take precedence. Allow time for the database to initialize. To mount a host directory on Linux, [grant access](../systemd/README.md) first, then use `-v /absolute/source:/target:ro`. Writable mounts require a writable grant.

List named volumes with `roka volume ls`. Removing a container keeps its data. Use `roka volume rm db-data` to permanently delete the volume after removing all containers that use it, including stopped ones.

For one-shot Linux jobs, use `roka run --job --name migrate IMAGE COMMAND`. A separate systemd user unit records the result even if the supervisor restarts. Use `roka inspect migrate` to check it and `roka rm migrate` to discard it. Jobs exclude automatic removal and restarts.

Container records last for the current boot. After a reboot, Roka can reclaim a container's writable layer and logs. Store persistent data in a volume or a granted host directory. Local images and the builder cache live separately.

For short diagnostics, plain `roka exec` returns UTF-8 text with a 15-second timeout and a 64 KiB limit per stream. Use `roka exec --stream` for long-running commands and binary output, `-i` to pipe binary input, or `-it` for a shell with terminal resizing. Streaming commands return the process exit code. A terminal combines stdout and stderr. Closing the client ends its exec session.

To limit a service, use `--cpus 0.5 --pids-limit 64 --memory 256m`. Add `--memory-swap 256m` to set the total memory plus swap limit to the same value and disable swap.

If the supervisor restarts, a foreground wait can reconnect for up to a minute per outage. Interrupted status queries such as `roka ps` and `roka inspect` retry for up to three seconds. Roka never automatically repeats a command that changes container state after a lost reply.

If a foreground client disconnects, a `--rm` command can still complete. The supervisor [collects the container after exit](../systemd/README.md#start-the-services). If Roka reports an unknown outcome, check the command's effects before retrying.

### Manage local images

```sh
roka images --json
roka image inspect hello
roka tag hello registry.example.org/team/hello:v1
roka push registry.example.org/team/hello:v1
roka save hello -o hello.tar
roka load -i hello.tar -t restored
roka image rm restored
```

`roka push IMAGE [DESTINATION]` publishes a stored image without a rebuild. Registry operations use the supervisor account's Skopeo credentials. On macOS this is the guest account. Roka retains compressed layers with the unpacked filesystem for export. Rebuild or pull older images once to add any missing layers.

`save` writes a single-image OCI archive to stdout or a new file. `load` accepts this format and Roka's Docker archives. It imports by verified config ID and only applies the tag you request. Removing a tag leaves its image available by ID. Use `roka image rm sha256:…` to remove an unused image after removing its aliases.

### Reclaim local image space

Use `roka system df` or `roka system df --json` to see allocated and reclaimable bytes for images and the default builder cache. The volume and container counts include stopped tasks. Their data, logs and writable layers are outside the byte totals.

`roka system prune` previews image cleanup. Add `--builder` to include unused build cache entries. Review the report and repeat the same command with `--apply` to delete eligible entries. Active build and export leases protect their inputs. Keep each external image pin on both commands. Neither command deletes named volumes.

Run `roka image prune` to list unused image IDs and their allocated image bytes, including retained layers. Add `--apply` to recheck eligibility and delete those that qualify. The estimate can differ from the space returned to the filesystem.

Roka keeps tagged images, other aliases, images held by running or stopped containers, active leases and images published in the last ten minutes. For a deployment or rollback that refers to an untagged image by ID, pass `--keep IMAGE` for each full config ID on **both** the preview and apply commands. Unknown pins abort the operation. Pruning leaves volumes, installations and the builder cache alone.
