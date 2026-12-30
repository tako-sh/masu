# Rootless runtime

Roka runs as a regular Linux user. The CLI connects to a private Unix socket. Each user has their own image store, log files and container processes. Use a separate account for each trust boundary.

## Prerequisites

- Native Linux amd64 or arm64 with user namespaces, rootless OverlayFS, TUN, nftables, cgroup v2 and a systemd user manager. The manager needs delegated CPU, memory and PID controllers. Use a recent systemd with `DelegateSubgroup` and `systemd-run --expand-environment`.
- Subordinate ranges in `/etc/subuid` and `/etc/subgid`, the `newuidmap` and `newgidmap` helpers, and util-linux with `unshare --map-auto`.
- slirp4netns, iproute2, nftables with FIB support, coreutils, Bubblewrap and Skopeo. The kernel needs veth support.
- For named networks and service DNS, also install Netavark and Aardvark DNS.
- [umoci 0.6.0](https://github.com/opencontainers/umoci/releases/tag/v0.6.0) at `/usr/bin/umoci` or `/usr/local/libexec/roka/umoci`. Roka checks this version before unpacking images.
- For source builds only, a recent Rust toolchain, C/C++ build tools, pkg-config, CMake and libseccomp development files (Debian package `libseccomp-dev`).

## Install

Build from source until the first Roka release is available. Only the system-wide binary installation needs elevated privileges.

**Source build** — run these commands from the repository root.

```sh
cargo build --workspace --release --locked
sudo install -m 755 target/release/roka target/release/roka-runtime target/release/roka-run /usr/local/bin/
```

**[Packslip](https://packslip.dev/docs/install/)** verifies a signed release and installs all three binaries. Enter the directory containing the bundled service files.

```sh
sudo packslip install github.com/tako-sh/roka
cd "$(dirname "$(readlink -f /usr/local/bin/roka)")"
```

**Manual download** — get the Linux archive for your architecture and the matching `.sha256` file from [GitHub Releases](https://github.com/tako-sh/roka/releases). Run `sha256sum -c roka-v*.tar.gz.sha256` before extracting. From the extracted directory, install the binaries together.

```sh
sudo install -m 755 roka roka-runtime roka-run /usr/local/bin/
```

## Start the services

From the same directory, set up the services in the intended user's login session.

```sh
mkdir -p ~/.config/systemd/user
install -m 644 systemd/*.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now roka-runtime.service
roka doctor
roka run --rm alpine:latest echo hello
```

`roka doctor` reports all checks and exits with status 1 if any fail. It checks for host helpers and the TUN device, runs the same umoci version check as the unpacker, reads the live anchor's ID maps and delegated controllers, and checks the supervisor's CLI protocol. It never pulls an image or starts a container. The final command above exercises the full launch path. For a supervisor-only check, use `roka-runtime runtime-ctl check`.

If `roka doctor` reports quarantined tasks, use `journalctl --user -u roka-runtime.service -b` to find the recovery error for each listed task ID. Roka reserves their names and suspends image and installation collection until it can reconcile their state. Resolve the reported cause, restart only the supervisor with `systemctl --user restart roka-runtime.service`, then check `roka doctor` and `roka ps -a` again. Preserve task records while a worker may still be running.

Use `loginctl enable-linger "$USER"` if workloads need to stay up after logout. The namespace anchor retains workload scopes and network namespaces across supervisor restarts. Restart only `roka-runtime.service` when testing supervisor recovery. Stopping the anchor disrupts running containers.

When upgrading, install `roka`, `roka-runtime` and `roka-run` together. Refresh the unit files and run `systemctl --user daemon-reload`. The new, lighter anchor takes effect on the next clean start. Run `systemctl --user restart roka-runtime.service` so the supervisor and its launch workers use the same version as the CLI.

Each standalone container gets its own network namespace and a routed virtual Ethernet pair. Roka installs isolation rules in the user's private network namespace when the runtime starts. Outbound traffic goes through slirp4netns. Containers cannot connect directly to each other's private addresses. Publish ports with `-p` to reach them on host loopback.

Removing a standalone container disconnects its link and releases its published ports. If a diagnostic tool still holds the container’s network namespace, you may see a down interface until the tool exits. Roka skips that address until Linux removes the interface.

Containers launched with `roka run --rm` are single-use. The CLI normally removes the container after it finishes reading both output streams. If the client disconnects, the runtime lets the command finish and removes the container after a 60-second grace period. Restarting the supervisor restores this cleanup policy. If the supervisor loses the original exit status, the CLI reports an unknown outcome and exits with code 1. Check the command’s effects before retrying it.

## Host access for embedded services

By default the runtime denies external host directory mounts and only publishes ports on loopback. The service account controls these grants. Every client with access to its socket shares them. Use separate accounts to isolate clients.

For example, a drop-in for `roka-runtime.service` can allow a read-only source directory per project and a shared writable output directory.

```ini
[Service]
Environment='ROKA_BIND_RULES=[{"source":"/srv/projects/*/files","target":"/src"},{"source":"/srv/output","target":"/out","writable":true}]'
```

Each `*` in a source matches one identifier, such as `demo`. The first directory must be literal. Host directories must already exist and paths cannot contain symlinks. A target of `*` permits any otherwise valid container destination. Use an exact target when possible. These rules replace the old directory layout under `ROKA_DATA_DIR`. Named volumes and installer caches use separate runtime-managed storage.

To allow a private IPv6 listener, set the same `Environment=ROKA_PEER_PORTS=8080,8443` in drop-ins for both `roka-runtime.service` and `roka-runtime-network.service`. Host and target TCP ports must match and be at least 1024. The requested address must belong to the host and be unique-local. Labels cannot enable host access.

Run `systemctl --user daemon-reload` and restart the affected services during a maintenance window. For an upgrade to launch protocol 2, update the CLI, launcher, supervisor and embedding client together. Use `Service.volume_project` for qualified volume names, `Network::native` for a private gateway, and an explicit install cache target and scope for prepared layers.

## Troubleshooting

```sh
systemctl --user status roka-runtime{,-network,-anchor}.service
journalctl --user -u 'roka-runtime*' -n 100 --no-pager
```

Task records are private to the current boot under `$XDG_RUNTIME_DIR/roka-oci`. Images, volumes, writable layers and logs live in `~/.local/share/roka-runtime`. At startup the supervisor reclaims writable layers and logs whose task records have disappeared, including after a reboot. Images and persistent volumes survive this cleanup. The builder uses a separate cache under `~/.cache/roka/builder` by default. Run the CLI as the same user that owns the runtime.
