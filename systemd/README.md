# Rootless runtime

Roka runs as a regular Linux user. The CLI connects to a private Unix socket. Each user has their own image store, log files and container processes. Use a separate account for each trust boundary.

## Prerequisites

- Prebuilt packages require glibc 2.38 or newer on amd64 and 2.39 or newer on arm64. Check with `getconf GNU_LIBC_VERSION`. CI tests both on Ubuntu 24.04.
- Native Linux amd64 or arm64 with user namespaces, rootless OverlayFS, TUN, nftables, cgroup v2 and a running systemd user manager. The manager needs delegated CPU, memory and PID controllers. Use a recent systemd with `DelegateSubgroup` and `systemd-run --expand-environment`.
- Subordinate ranges in `/etc/subuid` and `/etc/subgid`, the `newuidmap` and `newgidmap` helpers, and util-linux with `unshare --map-auto`.
- slirp4netns, iproute2, nftables with FIB support, coreutils, libseccomp, Bubblewrap and Skopeo. The kernel needs veth support.
- For named networks and service DNS, install Netavark 1.10 or later with nftables support and a matching Aardvark DNS.
- [umoci 0.6.0](https://github.com/opencontainers/umoci/releases/tag/v0.6.0) at `/usr/bin/umoci` or `/usr/local/libexec/roka/umoci`. Roka checks this version before unpacking images.
- For source builds only, a recent Rust toolchain, C/C++ build tools, pkg-config, CMake and libseccomp development files (Debian package `libseccomp-dev`).

On Ubuntu 24.04, an administrator can install the packaged dependencies with the following command. Install umoci separately at the version above.

```sh
sudo apt-get install uidmap util-linux dbus-user-session slirp4netns iproute2 nftables \
  bubblewrap skopeo libseccomp2 netavark aardvark-dns
```

Confirm that the user manager can run services with `systemctl --user list-units`. If controllers are missing, ask the administrator to set `Delegate=cpu memory pids cpuset` in a `[Service]` drop-in for `user@<uid>.service` and start a fresh login session. On hosts restricting unprivileged user namespaces, the local policy must permit `unshare` and `bwrap`. Roka recognizes administrator-provided helpers in `/usr/local/libexec/roka/userns/`. Put that directory on your PATH for builds if using those helpers.

## Install

Use a normal login session for the account that will own the containers. Download and verify the [Roka v0.1.0 Linux package](https://github.com/tako-sh/roka/releases/tag/v0.1.0) for your architecture.

```sh
arch=$(uname -m | sed 's/^x86_64$/amd64/; s/^aarch64$/arm64/')
release=https://github.com/tako-sh/roka/releases/download/v0.1.0
bundle=roka-v0.1.0-linux-$arch
curl -fLO "$release/$bundle.tar.gz" &&
curl -fLO "$release/$bundle.tar.gz.sha256" &&
sha256sum -c "$bundle.tar.gz.sha256" &&
tar -xzf "$bundle.tar.gz" &&
cd "$bundle"
```

To verify the release signature with [Packslip](https://packslip.dev/docs/verifying/), run these commands from the extracted directory.

```sh
curl -fLO "$release/packslip.sigstore.json" &&
packslip verify packslip.sigstore.json --artifact "../$bundle.tar.gz" \
  --issuer https://token.actions.githubusercontent.com \
  --identity https://github.com/tako-sh/roka/.github/workflows/release.yml@refs/tags/v0.1.0
```

Ubuntu 24.04 ships Netavark 1.4, which lacks the nftables driver. If you need named networks on that system, run `bash systemd/install-network-helpers.sh` from the package or checkout before starting services. The script verifies pinned Debian 13 packages for amd64 or arm64, then uses sudo to install just Netavark and Aardvark DNS 1.14 under `/usr/local/libexec/roka/`. These take precedence for Roka only. They require glibc 2.39 or newer. Check `roka doctor` for a bridge warning. Direct networking works without these helpers.

From the extracted directory, install without sudo.

```sh
./roka system install
```

The CLI installs itself, its adjacent `roka-runtime` and `roka-run` executables, and three embedded user services. It enables the supervisor, starts it and runs `roka doctor`. The installer uses `~/.local/lib/roka` for its files and links the commands into `~/.local/bin`. It leaves unrelated files and service drop-ins in place. It does not install host packages or change system policy.

Put `~/.local/bin` first on your PATH, then check a full launch.

```sh
export PATH="$HOME/.local/bin:$PATH"
roka run --rm alpine:latest echo hello
```

For a source build, run `cargo build --workspace --release --locked` from the repository root, then `target/release/roka system install`.

### Upgrade and rollback

Keep your previous verified archive. Run `./roka system install` from the new extracted archive to upgrade, or from the previous archive to roll back. All commands and service files switch together. A failed supervisor start or doctor check restores the previous installation and restarts its supervisor. If restoration reports an error, check the user journal below and rerun the last known good package.

Only the supervisor restarts during an upgrade. The network broker and namespace anchor pick up their new versions at the next clean start. Avoid starting new tasks while the supervisor restarts. The installer leaves image, volume and task storage alone. Rolling back binaries does not revert application data. Back up persistent data and check the release notes for compatibility before changing versions.

## Start the services

**System-wide binaries.** For an existing installation under `/usr/local/bin`, continue using the commands below instead of mixing the two installation methods. Install all three binaries together from the extracted release. For a source build, use the binaries in `target/release/` and the service files from the repository root. [Packslip](https://packslip.dev/docs/install/) users can use `sudo packslip install github.com/tako-sh/roka` for a signed release and run the service commands from the directory containing the bundled `systemd/` files.

```sh
sudo install -m 755 roka roka-runtime roka-run /usr/local/bin/
```

Run these commands as the service owner on first install and each system-wide upgrade.

```sh
mkdir -p ~/.config/systemd/user
install -m 644 systemd/*.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable roka-runtime.service
systemctl --user restart roka-runtime.service
roka doctor
```

`roka doctor` reports all checks and exits with status 1 if any fail. It checks for host helpers and the TUN device, runs the same umoci version check as the unpacker, reads the live anchor's ID maps and delegated controllers, and checks the supervisor's CLI protocol. It never pulls an image or starts a container. For a supervisor-only check, use `roka-runtime runtime-ctl check`.

If `roka doctor` reports quarantined tasks, use `journalctl --user -u roka-runtime.service -b` to find the recovery error for each listed task ID. Roka reserves their names and suspends image and installation collection until it can reconcile their state. Resolve the reported cause, restart only the supervisor with `systemctl --user restart roka-runtime.service`, then check `roka doctor` and `roka ps -a` again. Preserve task records while a worker may still be running.

Use `loginctl enable-linger "$USER"` if workloads need to stay up after logout. The namespace anchor retains workload scopes and network namespaces across supervisor restarts. Restart only `roka-runtime.service` when testing supervisor recovery. Stopping the anchor disrupts running containers.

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
