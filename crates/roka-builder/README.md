# Dockerfile builds

`roka build . -t app` reads the project's Dockerfile and builds a Linux image with Roka's native builder. Use `-f` to select another Dockerfile or `--target` to stop at a named stage. On Linux, `--oci DIR` exports an OCI layout without loading the image into the runtime.

## Local inputs

Use `--build-context NAME=DIR` to supply another directory for `FROM`, `COPY --from` or a `RUN` bind mount. Each directory has its own `.dockerignore`. On macOS, named directories must be inside the project shared with the VM.

```sh
roka build . --build-context assets=./assets --build-arg VERSION=1.2 -t app
```

```dockerfile
FROM scratch
ARG VERSION
LABEL org.opencontainers.image.version=$VERSION
COPY --from=assets --parents /dist/./css/*.css /web/
```

This copies `assets/dist/css/main.css` to `/web/css/main.css`. The `/./` marks where to start preserving directories. Without it, `--parents` keeps the entire source path. You can also use repeatable `--exclude`, `--link`, `--chown` and octal or symbolic modes such as `--chmod=u=rwX,go=rX`.

Pass `--build-arg VERSION` to inherit a value from the caller's environment. If the variable is unset, the Dockerfile default applies.

## Downloads and archives

`ADD` extracts local tar archives by default. Use `--unpack=false` to keep the archive as a file. HTTP(S) downloads default to a single file with mode `0600`. Use `--unpack=true` to extract a downloaded tar archive. Roka reads plain, gzip and Zstandard tar archives.

Pin a download with `ADD --checksum=sha256:<digest> https://example.org/package.tar /package.tar`. The builder verifies the downloaded bytes before extracting or reusing a layer. Downloads are limited to 8 GiB. URLs with embedded credentials and HTTPS redirects to HTTP are rejected. The `--network none` option controls `RUN` commands. Image pulls and remote `ADD` still need network access.

## Build secrets

```sh
roka build . --secret id=npmrc,src="$HOME/.npmrc" --secret id=token,env=API_TOKEN
```

```dockerfile
RUN --mount=type=secret,id=npmrc,target=/root/.npmrc,required npm ci
RUN --mount=type=secret,id=token,env=API_TOKEN,required ./fetch-assets
```

The first command sees a read-only file. The second sees an environment variable. Mounts last for one step. Specifying both `target` and `env` exposes both forms. A changed secret invalidates that step's cache. Each secret is limited to 16 MiB. The macOS VM also limits the entire encoded request to 1 MiB.

Keep secret files outside all build contexts. Use trusted commands because a command can still print a secret or copy it into the image.

## Compatibility limits

Roka uses its built-in Dockerfile parser. It does not load custom frontends from `# syntax=`. All stages must use the requested target platform. Stage and mount source names must be literal. Git sources for `ADD`, SSH agent forwarding, cache mounts seeded with `from` or `source`, `RUN --device` and `RUN --security=insecure` are unsupported.
