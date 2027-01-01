# Rootless runtime

Runs as a regular Linux user; the CLI connects to a private per-user Unix socket. Use one account per trust boundary.

## Prerequisites

- Prebuilt packages: glibc 2.38+ (amd64) or 2.39+ (arm64); CI tests Ubuntu 24.04.
- Linux amd64/arm64 with user namespaces, rootless OverlayFS, TUN, nftables, cgroup v2 and a systemd user manager with delegated `cpu memory pids cpuset` controllers, `DelegateSubgroup` and `systemd-run --expand-environment`.
- Subordinate ranges in `/etc/subuid` and `/etc/subgid`, `newuidmap`/`newgidmap`, `unshare --map-auto`; `slirp4netns`, `iproute2`, nftables (FIB), coreutils, libseccomp, Bubblewrap, Skopeo and kernel veth support.
- Named networks/DNS: Netavark 1.10+ with nftables support and matching Aardvark DNS.
- [umoci 0.6.0](https://github.com/opencontainers/umoci/releases/tag/v0.6.0) at `/usr/bin/umoci` or `/usr/local/libexec/roka/umoci`.
- Source builds: Rust, C/C++ toolchain, pkg-config, CMake, `libseccomp-dev`.

Ubuntu 24.04:

```sh
sudo apt-get install uidmap util-linux dbus-user-session slirp4netns iproute2 nftables \
  bubblewrap skopeo libseccomp2 netavark aardvark-dns
```

The optional `io` controller supplies per-container block read and write counts. Without delegation these fields are null.

Install umoci separately. Confirm `systemctl --user list-units` works; missing controllers need `Delegate=cpu memory pids cpuset io` for `user@<uid>.service` and a fresh login. Hosts restricting user namespaces must permit `unshare` and `bwrap`; admin helpers in `/usr/local/libexec/roka/userns/` are recognized (put on `PATH` for builds). Ubuntu 24.04’s Netavark 1.4 lacks nftables; for named networks run `bash systemd/install-network-helpers.sh` before starting services.

## Install

Run the [install script](../README.md#install); it verifies checksum and runs `roka system install`. The installer copies `roka`, `roka-runtime`, `roka-run` and the optional [Docker adapter](../crates/roka-docker) to `~/.local/lib/roka`, links them into `~/.local/bin`, writes three embedded user units, enables/starts the supervisor and runs `roka doctor` without sudo. It preserves unrelated files/drop-ins and does not install host packages. Source build: `cargo build --workspace --release --locked` then `target/release/roka system install`. Add `~/.local/bin` to `PATH`.

### Upgrade and rollback

Keep the previous verified archive. Newer/older install scripts upgrade/roll back all commands and units together. Failed start or doctor check restores the previous release and restarts it; check the user journal and rerun last good package if restoration fails. Only the supervisor restarts; broker/anchor pick up versions at the next clean start. Avoid new tasks during restart. Storage persists; rolling back binaries does not revert application data. See `src/install.rs`.

## Start the services

For an existing `/usr/local/bin` or Packslip system-wide install, do not mix with the user installer. Install the binaries together from the release, source `target/release/`, or `sudo packslip install github.com/tako-sh/roka`, then run as the service owner:

```sh
sudo install -m 755 roka roka-runtime roka-run roka-docker /usr/local/bin/
mkdir -p ~/.config/systemd/user
install -m 644 systemd/*.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable roka-runtime.service
systemctl --user restart roka-runtime.service
roka doctor
```

`roka doctor` checks host helpers, TUN, umoci, live anchor ID maps/controllers and supervisor protocol; supervisor-only check: `roka-runtime runtime-ctl check`. Use `loginctl enable-linger "$USER"` for workloads after logout. Restart only `roka-runtime.service` for supervisor recovery; stopping the anchor disrupts containers. Published ports bind loopback; standalone containers are isolated on their own network namespace. `--rm` containers are removed after exit, including a 60-second grace period after client disconnect. Unknown command outcomes exit 1; check effects before retrying. Quarantined tasks: preserve records and use [Troubleshooting](#troubleshooting).

## Published ports and host access

Linux binds published ports to `127.0.0.1`. Use `roka run -p 5353:53/udp` for UDP and `-p 5353:53` for TCP. A service can publish both. In Rust, use `Service::udp_ports` alongside `Service::ports`. The broker keeps UDP sockets reserved across supervisor restarts. Each task supports up to 256 simultaneous UDP clients across its published ports. Idle client mappings expire after 30 seconds.

Host loopback access stays disabled. To expose a hostname for an already reachable host interface, put a numeric, non-loopback IPv4 address in the supervisor's systemd drop-in, replacing the example with the address of the host.

```ini
[Service]
Environment=ROKA_HOST_GATEWAY=192.0.2.10
```

Reload the user manager and restart `roka-runtime.service`. Newly created containers with an external route get `host.docker.internal` in `/etc/hosts`. An explicit address in `extra_hosts` takes precedence. Containers on internal-only networks receive no automatic entry. This setting does not change routing, firewall rules or which interfaces a host service listens on.

## Host access for embedded services

Host binds are denied and ports bind loopback by default. Grants belong to the service account and are shared by all socket clients. Example `roka-runtime.service` drop-in:

```ini
[Service]
Environment='ROKA_BIND_RULES=[{"source":"/srv/projects/*/files","target":"/src"},{"source":"/srv/output","target":"/out","writable":true}]'
```

Each `*` matches one identifier; the first directory must be literal; host directories must exist and no path may contain symlinks; target `*` permits any destination (prefer exact). Named volumes and installer caches use separate runtime-managed storage. For a private IPv6 listener, set `ROKA_PEER_PORTS=8080,8443` on both `roka-runtime.service` and `roka-runtime-network.service`; ports must match, be >=1024 and use a unique-local host address. Labels cannot enable host access. Reload/restart affected services after drop-in changes. Protocol 2 upgrades require updating CLI, launcher, supervisor and embedding client together; see source for `Service.volume_project`, `Network::native` and prepared-layer install cache options.

## Troubleshooting

```sh
systemctl --user status roka-runtime{,-network,-anchor}.service
journalctl --user -u 'roka-runtime*' -n 100 --no-pager
```

Task records are boot-local under `$XDG_RUNTIME_DIR/roka-oci`. Images, volumes, writable layers and logs live in `~/.local/share/roka-runtime`; the builder cache defaults to `~/.cache/roka/builder`. Startup reclaims writable layers and logs missing task records, including after reboot; images and volumes persist. Run the CLI as the runtime owner. Quarantined tasks block name reuse and garbage collection until reconciled; preserve records, resolve the reported cause, restart only `roka-runtime.service`, and recheck `roka doctor` and `roka ps -a`.
