# Copy a local image or volume into Roka

`roka import` copies an image or named volume once from a local engine such as Docker Desktop or OrbStack. It needs the Docker CLI on your host and a running source engine. Pick a local Unix-socket context from `docker context ls`; the command leaves your active context alone. It doesn't pull images, stop containers, or delete source data. Once the copy finishes, Roka runs on its own.

## Images

```sh
roka import --context desktop-linux image myapp:dev -t myapp:dev
roka run --rm myapp:dev
```

Pick one local image for the platform Roka runs on, using a tag or image ID. The command calls `docker image save` and then runs Roka's usual image checks. Multi-image exports are out, and layers over Roka's combined 512 MiB storage limit are out too. Leave enough room in your temp directory for the Docker export and a second copy of the image data. Omit `-t` to load by ID only; supplying `-t` assigns or replaces that tag in Roka.

## Named volumes

Stop every writer and container using the source volume before copying, and keep them stopped while it runs. Roka checks for running containers before and after export, but that can't catch every concurrent write or give you a consistent snapshot of a live database. Your database will have opinions about this.

```sh
roka import --context orbstack volume shop_db --helper-image busybox:1.37 --as db
roka run --rm -v db:/data:ro myapp:dev
```

Choose a trusted image already present in the source engine that has a working `/bin/tar`. The helper can read the whole volume. Roka resolves its local image ID and runs a temporary container with networking disabled, a read-only root filesystem, and a read-only volume mount with copy-up disabled. The archive needs temporary space on the host.

The copy becomes a new standalone Roka volume. Omit `--as` to reuse the source name. Roka never overwrites an existing volume. Ordinary files, directories, and symbolic links work. Numeric owners must fit Roka's user namespace. Avoid hard links, special files, and data that needs ACLs or extended attributes. Container state, Compose projects, and engine metadata are not part of the copy.