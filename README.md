# Masu

Build Linux container images from Dockerfiles without Docker or BuildKit.

```sh
cargo build --release
./target/release/masu build . -t example:latest --oci ./image
```

Use `--docker-tar image.tar` for a Docker archive or `--push registry.example.org/team/app:tag` to publish an image. Build steps run in Linux namespaces. Rootless builds need user namespaces, util-linux and subordinate UID/GID ranges.
