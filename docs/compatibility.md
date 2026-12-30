# Dockerfile compatibility

The [compatibility workflow](https://github.com/tako-sh/roka/actions/workflows/compatibility.yml) exercises the packaged Linux engine on native Ubuntu 24.04 amd64 and arm64 runners. Check the summary for each architecture and commit before relying on a particular combination. The workflow runs weekly and on demand. It needs registry access and stays separate from ordinary pull request checks.

Each fixture builds from a public multi-architecture image, builds again using the same cache, and checks that both builds return the same image ID. The test starts a detached container, publishes one TCP port on loopback, verifies the HTTP response and removes the container.

| Fixture | Base tag | What it checks |
| --- | --- | --- |
| [Python](../tests/compatibility/python) | `python:3.13-slim-bookworm` | Context filtering with `.dockerignore`, virtual environment, bytecode compilation and a numeric user |
| [Node.js](../tests/compatibility/node) | `node:22-alpine` | Offline `npm ci` with a local dependency, cache mount, named ownership and a non-root server |
| [nginx](../tests/compatibility/nginx) | `nginx:stable-alpine` | Static content, inherited image entrypoint and command, forwarding to container port 80 |
| [Go](../tests/compatibility/go) | `golang:1.25-alpine` | Compiler cache mount, static build and `COPY --from` into `scratch` |
| [Rust](../tests/compatibility/rust) | `rust:1.90-alpine` | Static musl build and a non-root `scratch` container |

These checks cover the specific Dockerfiles in the table. They do not cover arbitrary dependencies, cross-compilation, external package installations, Compose files or macOS. The base tags can move. The first build refreshes each tag with `--pull`. All `RUN` instructions execute with `--network none`.

The workflow also runs [PostgreSQL 16](../tests/database.sh) on a named bridge. A separate client resolves the database alias and inserts a record. The test removes the server, starts another with the same volume, reads the record through a fresh client and removes the volume. Database ports stay private. Run `bash tests/database.sh` separately to check this path.

## Reproduce locally

Set up the [Linux runtime](../systemd/README.md#install) and install Bash and curl 7.71 or later. From the repository root, run all fixtures or choose one by directory name.

```sh
bash tests/compatibility.sh
ROKA_COMPAT_PORT=18091 bash tests/compatibility.sh node
```

The suite uses port 18090 by default. It leaves images tagged `localhost/roka-compat-<fixture>:test` and the build cache in the current user's stores. The Go and Rust compiler images can take several gigabytes of disk space.
