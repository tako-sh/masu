# Rootless runtime

Roka runs as a regular Linux user. The CLI talks to a private per-user Unix socket. Give each trust boundary its own account.

## Prerequisites

- Prebuilt packages need glibc 2.38+ on amd64 or 2.39+ on arm64. CI tests Ubuntu 24.04.
- Linux amd64/arm64 with user namespaces, rootless OverlayFS, TUN, nftables, cgroup v2, and a systemd user manager that delegates `cpu memory pids cpuset`, supports `DelegateSubgroup`, and has `systemd-run --expand-environment`.
- Subordinate ranges in `/etc/subuid` and `/etc/subgid`, `newuidmap`/`newgidmap`, `unshare --map-auto`, `slirp4netns`, `iproute2`, nftables (FIB), coreutils, libseccomp, Bubblewrap, Skopeo, and kernel veth support.
- Named networks and DNS need Netavark 1.10+ with nftables support and a matching Aardvark DNS.
- [umoci 0.6.0](https://github.com/opencontainers/umoci/releases/tag/v0.6.0) at `/usr/bin/umoci` or `/usr/local/libexec/roka/umoci`.
- Source builds need Rust, a C/C++ toolchain, pkg-config, CMake, and `libseccomp-dev`.

On Ubuntu 24.04:

```sh
sudo apt-get install uidmap util-linux dbus-user-session slirp4netns iproute2 nftables \
  bubblewrap skopeo libseccomp2 netavark aardvark-dns
```

The optional `io` controller gives you per-container block read and write counts. Without delegation those fields come back null.

Install umoci separately. Check that `systemctl --user list-units` works. Missing controllers mean adding `Delegate=cpu memory pids cpuset io` for `user@<uid>.service` and starting a fresh login. Hosts that restrict user namespaces must permit `unshare` and `bwrap`; admin helpers in `/usr/local/libexec/roka/userns/` are recognized (put them on `PATH` for builds). Ubuntu 24.04 ships Netavark 1.4 without nftables support; for named networks, run `bash systemd/install-network-helpers.sh` before starting the services.

## Install

Run the [install script](../README.md#install). It verifies the checksum and runs `roka system install`. The installer copies `roka`, `roka-runtime`, `roka-run`, and the optional [Docker adapter](../crates/roka-docker) to `~/.local/lib/roka`, links them into `~/.local/bin`, writes three embedded user units, enables and starts the supervisor, and runs `roka doctor` without sudo. It leaves unrelated files and drop-ins alone and doesn't install host packages. Building from source? Run `cargo build --workspace --release --locked`, then `target/release/roka system install`. Make sure `~/.local/bin` is on your `PATH`.

### Upgrade and rollback

Keep the previous verified archive around. Newer and older install scripts upgrade or roll back all commands and units together. If startup or the doctor check fails, the installer restores the previous release and restarts it. Check the user journal if restoration fails, and reinstall the last good package. The supervisor and network broker restart together. The namespace anchor keeps running. Existing network connections may need to reconnect, so avoid starting new tasks during the restart. Storage persists; rolling back binaries doesn't roll back application data. See `src/install.rs`.

## Start the services

If you already have a `/usr/local/bin` or Packslip system-wide install, don't mix it with the user installer. Install the binaries together from a release, from source `target/release/`, or with `sudo packslip install github.com/tako-sh/roka`, then run these as the service owner:

```sh
sudo install -m 755 roka roka-runtime roka-run roka-docker /usr/local/bin/
mkdir -p ~/.config/systemd/user
install -m 644 systemd/*.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable roka-runtime.service
systemctl --user restart roka-runtime-network.service roka-runtime.service
roka doctor
```

`roka doctor` checks host helpers, TUN, umoci, the live anchor's ID maps and controllers, and the supervisor protocol. To check only the supervisor, run `roka-runtime runtime-ctl check`. Use `loginctl enable-linger "$USER"` if workloads should survive logout. Restart only `roka-runtime.service` to recover the supervisor; stopping the anchor disrupts containers. Published ports bind loopback, and standalone containers sit in their own network namespace. `--rm` containers are removed after exit, including after a 60-second grace period when a client disconnects. An unknown command outcome exits 1; inspect the effects before retrying. For quarantined tasks, preserve the records and see [Troubleshooting](#troubleshooting).

## Published ports and host access

Linux binds published ports to `127.0.0.1`. Use `roka run -p 5353:53/udp` for UDP and `-p 5353:53` for TCP. A service can publish both. In Rust, use `Service::udp_ports` alongside `Service::ports`. The broker keeps UDP sockets reserved across supervisor restarts. Each task can have up to 256 simultaneous UDP clients across its published ports, and idle client mappings expire after 30 seconds.

Host loopback access is off by default. To give containers a hostname for an already reachable host interface, put a numeric, non-loopback IPv4 address in a systemd drop-in for the supervisor, replacing the example address:

```ini
[Service]
Environment=ROKA_HOST_GATEWAY=192.0.2.10
```

Reload the user manager and restart `roka-runtime.service`. New containers with an external route get `host.docker.internal` in `/etc/hosts`; an explicit address in `extra_hosts` wins. Containers on internal-only networks get no automatic entry. This setting doesn't change routing, firewall rules, or which interfaces a host service listens on.

## Host access for embedded services

Host binds are denied, and ports bind loopback, by default. Grants belong to the service account and are shared by all socket clients. Example `roka-runtime.service` drop-in:

```ini
[Service]
Environment='ROKA_BIND_RULES=[{"source":"/srv/projects/*/files","target":"/src"},{"source":"/srv/output","target":"/out","writable":true}]'
```

Each `*` matches one identifier, and the first directory must be literal. Host directories must exist, and no path may contain symlinks. A target of `*` permits any destination, though exact targets are better. Named volumes and installer caches use separate runtime-managed storage. For a private IPv6 listener, set `ROKA_PEER_PORTS=8080,8443` on both `roka-runtime.service` and `roka-runtime-network.service`. The ports must match, be at least 1024, and use a unique-local host address. Labels can't enable host access. Reload or restart the affected services after changing drop-ins. Roka 0.3 uses control protocol 4. Upgrade the CLI, runtime services, and embedded Rust clients together.

## Troubleshooting

```sh
systemctl --user status roka-runtime{,-network,-anchor}.service
journalctl --user -u 'roka-runtime*' -n 100 --no-pager
```

Task records live under `$XDG_RUNTIME_DIR/roka-oci` and don't survive a reboot. Images, volumes, writable layers, and logs live in `~/.local/share/roka-runtime`; the builder cache defaults to `~/.cache/roka/builder`. On startup, Roka reclaims writable layers and logs whose task records are gone, including after a reboot. Images and volumes persist. Run the CLI as the runtime owner. Quarantined tasks block name reuse and garbage collection until you reconcile them: keep the records, fix the reported cause, restart only `roka-runtime.service`, then recheck `roka doctor` and `roka ps -a`.