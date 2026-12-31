# Security policy

Report privately via [GitHub advisories](https://github.com/tako-sh/roka/security/advisories/new) or [security@tako.sh](mailto:security@tako.sh). Include version/commit, OS, architecture, install method, expected behavior and impact. Keep credentials, private names and customer data out of public reports.

## Supported versions

Use the latest patch of the current minor. Upgrade CLI, supervisor and launcher together ([instructions](systemd/README.md#upgrade-and-rollback)); keep a verified previous archive and a separate backup of persistent data.

## Deployment boundary

- One Linux account per trust boundary. Anyone with runtime socket access controls workloads, logs, grants and registry credentials. Keep socket and state private; never expose the socket over the network.
- Rootless containers share the host kernel (user namespaces, subordinate IDs, capability restrictions, seccomp, delegated cgroups). Run trusted workloads; use separate hosts or VMs for mutually untrusted tenants. Independent isolation review is outstanding.
- Treat build contexts, Dockerfiles and images as executable code. Pin trusted digests, restrict network/resources and keep secrets out of contexts, layers, build arguments, command lines and logs.
- Ports bind loopback by default. Host binds require [explicit grants](systemd/README.md#host-access-for-embedded-services); prefer narrow read-only grants. Treat writable directories as container-controlled.
- The macOS guest retains images, logs and volumes. Treat its disk, shared project files and commands in the same VM as belonging to the same user.
- Preserve quarantined task records and follow [recovery guidance](systemd/README.md#troubleshooting). If a command outcome is unknown, check its effects before retrying.
