# Copy a local image or volume into Roka

Use `roka import` once per image or named volume. It needs the Docker CLI on
your host and a running source engine such as Docker Desktop or OrbStack.
Choose a local Unix socket context from `docker context ls`. The command leaves
your current context alone. It doesn't pull images, stop containers or delete
source data. Roka runs independently once the copy is complete.

## Images

```sh
roka import --context desktop-linux image myapp:dev -t myapp:dev
roka run --rm myapp:dev
```

Choose one local image for the platform Roka runs. Use a specific tag or
image ID. The command uses `docker image save` and Roka's normal image checks.
Multi-image exports and layers exceeding Roka's combined 512 MiB storage
limit are unsupported. Leave room in your temporary directory for the Docker
export and a second copy of its image data. Omit `-t` to load by ID only.
Supplying `-t` assigns or replaces that tag in Roka.

## Named volumes

Stop all writers and containers using the source volume before copying.
Keep them stopped and leave the volume in place throughout the copy. Roka
checks for running containers before and after export. This cannot detect
every concurrent change or guarantee a consistent snapshot of a live database.

```sh
roka import --context orbstack volume shop_db --helper-image busybox:1.37 --as db
roka run --rm -v db:/data:ro myapp:dev
```

Select a trusted image already present in the source engine with a working
`/bin/tar`. The helper can read the entire volume. Roka resolves its local
image ID and runs a temporary container with networking disabled, a read-only
root filesystem and a read-only volume mount with copy-up disabled.
The archive needs temporary space on the host.

The copy becomes a new standalone Roka volume. Omit `--as` to reuse the
source name. An existing Roka volume is never overwritten. Ordinary files,
directories and symbolic links are supported. Numeric owners must fit Roka's
user namespace. Avoid hard links, special files and data requiring ACLs or
extended attributes. Container state, Compose projects and engine metadata
are outside the scope of this copy.
