# Rootless runtime

Masu runs as a regular Linux user. The CLI connects to a private Unix socket. Each user has their own image store, log files and container processes. Use a separate account for each trust boundary.

## Prerequisites

- Native Linux amd64 or arm64 with user namespaces, rootless OverlayFS, TUN, nftables, cgroup v2 and a systemd user manager. The manager needs delegated CPU, memory and PID controllers. Use a recent systemd with `DelegateSubgroup` and `systemd-run --expand-environment`.
- Subordinate ranges in `/etc/subuid` and `/etc/subgid`, the `newuidmap` and `newgidmap` helpers, and util-linux with `unshare --map-auto`.
- Netavark, Aardvark DNS, slirp4netns, iproute2, nftables, coreutils, Bubblewrap and Skopeo.
- [umoci 0.6.0](https://github.com/opencontainers/umoci/releases/tag/v0.6.0) at `/usr/bin/umoci` or `/usr/local/libexec/masu/umoci`. Masu checks this version before unpacking images.
- For source builds only, a recent Rust toolchain, C/C++ build tools, pkg-config, CMake and libseccomp development files (Debian package `libseccomp-dev`).

## Install

From an extracted release archive, install all three binaries together.

```sh
sudo install -m 755 masu masu-runtime masu-run /usr/local/bin/
```

To build from source, run these commands from the repository root instead.

```sh
cargo build --workspace --release --locked
sudo install -m 755 target/release/masu target/release/masu-runtime target/release/masu-run /usr/local/bin/
```

In either case, set up the services from that same directory in the intended user's login session.

```sh
mkdir -p ~/.config/systemd/user
install -m 644 systemd/*.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now masu-runtime.service
masu-runtime runtime-ctl check
masu run --rm alpine:latest echo hello
```

Use `loginctl enable-linger "$USER"` if workloads need to stay up after logout. The namespace anchor retains workload scopes and network namespaces across supervisor restarts. Restart only `masu-runtime.service` when testing supervisor recovery. Stopping the anchor disrupts running containers.

## Troubleshooting

```sh
systemctl --user status masu-runtime{,-network,-anchor}.service
journalctl --user -u 'masu-runtime*' -n 100 --no-pager
```

Task records are private to the current boot under `$XDG_RUNTIME_DIR/masu-oci`. Images, volumes and logs live in `~/.local/share/masu-runtime`. The builder uses a separate cache under `~/.cache/masu/builder` by default. Run the CLI as the same user that owns the runtime.
