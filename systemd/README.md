# Rootless runtime

Masu runs as a regular Linux user. The CLI connects to a private Unix socket. Each user has their own image store, log files and container processes. Use a separate account for each trust boundary.

## Prerequisites

- Native Linux amd64 or arm64 with user namespaces, rootless OverlayFS, TUN, nftables, cgroup v2 and a systemd user manager. The manager needs delegated CPU, memory and PID controllers. Use a recent systemd with `DelegateSubgroup` and `systemd-run --expand-environment`.
- Subordinate ranges in `/etc/subuid` and `/etc/subgid`, the `newuidmap` and `newgidmap` helpers, and util-linux with `unshare --map-auto`.
- slirp4netns, iproute2, nftables with FIB support, coreutils, Bubblewrap and Skopeo. The kernel needs veth support.
- For named networks and service DNS, also install Netavark and Aardvark DNS.
- [umoci 0.6.0](https://github.com/opencontainers/umoci/releases/tag/v0.6.0) at `/usr/bin/umoci` or `/usr/local/libexec/masu/umoci`. Masu checks this version before unpacking images.
- For source builds only, a recent Rust toolchain, C/C++ build tools, pkg-config, CMake and libseccomp development files (Debian package `libseccomp-dev`).

## Install

Choose one installation method. Only the system-wide binary installation needs elevated privileges.

**Packslip** verifies the signed release and installs all three binaries. Enter the directory containing the bundled service files.

```sh
sudo packslip install github.com/tako-sh/masu
cd "$(dirname "$(readlink -f /usr/local/bin/masu)")"
```

**Manual download** — get the Linux archive for your architecture and the matching `.sha256` file from [GitHub Releases](https://github.com/tako-sh/masu/releases). Run `sha256sum -c masu-v*.tar.gz.sha256` before extracting. From the extracted directory, install the binaries together.

```sh
sudo install -m 755 masu masu-runtime masu-run /usr/local/bin/
```

**Source build** — run these commands from the repository root.

```sh
cargo build --workspace --release --locked
sudo install -m 755 target/release/masu target/release/masu-runtime target/release/masu-run /usr/local/bin/
```

## Start the services

From the same directory, set up the services in the intended user's login session.

```sh
mkdir -p ~/.config/systemd/user
install -m 644 systemd/*.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now masu-runtime.service
masu doctor
masu run --rm alpine:latest echo hello
```

`masu doctor` reports all checks and exits with status 1 if any fail. It checks for host helpers and the TUN device, runs the same umoci version check as the unpacker, reads the live anchor's ID maps and delegated controllers, and checks the supervisor's CLI protocol. It never pulls an image or starts a container. The final command above exercises the full launch path. For a supervisor-only check, use `masu-runtime runtime-ctl check`.

Use `loginctl enable-linger "$USER"` if workloads need to stay up after logout. The namespace anchor retains workload scopes and network namespaces across supervisor restarts. Restart only `masu-runtime.service` when testing supervisor recovery. Stopping the anchor disrupts running containers.

When upgrading, install `masu`, `masu-runtime` and `masu-run` together. Refresh the unit files and run `systemctl --user daemon-reload`. The new, lighter anchor takes effect on the next clean start. Run `systemctl --user restart masu-runtime.service` so the supervisor and its launch workers use the same version as the CLI.

Each standalone container gets its own network namespace and a routed virtual Ethernet pair. Masu installs isolation rules in the user's private network namespace when the runtime starts. Outbound traffic goes through slirp4netns. Containers cannot connect directly to each other's private addresses. Publish ports with `-p` to reach them on host loopback.

Removing a standalone container disconnects its link and releases its published ports. If a diagnostic tool still holds the container’s network namespace, you may see a down interface until the tool exits. Masu skips that address until Linux removes the interface.

Containers launched with `masu run --rm` are single-use. The CLI normally removes the container after it finishes reading both output streams. If the client disconnects, the runtime lets the command finish and removes the container after a 60-second grace period. Restarting the supervisor restores this cleanup policy. If the supervisor loses the original exit status, the CLI reports an unknown outcome and exits with code 1. Check the command’s effects before retrying it.

## Troubleshooting

```sh
systemctl --user status masu-runtime{,-network,-anchor}.service
journalctl --user -u 'masu-runtime*' -n 100 --no-pager
```

Task records are private to the current boot under `$XDG_RUNTIME_DIR/masu-oci`. Images, volumes, writable layers and logs live in `~/.local/share/masu-runtime`. At startup the supervisor reclaims writable layers and logs whose task records have disappeared, including after a reboot. Images and persistent volumes survive this cleanup. The builder uses a separate cache under `~/.cache/masu/builder` by default. Run the CLI as the same user that owns the runtime.
