# Security policy

Report vulnerabilities privately through [GitHub advisories](https://github.com/tako-sh/roka/security/advisories/new) or [security@tako.sh](mailto:security@tako.sh). Include the version or commit, OS, architecture, install method, expected behavior, and impact. Keep credentials, private names, and customer data out of public reports.

## Supported versions

Use the latest patch of the current minor release. Upgrade the CLI, supervisor, and launcher together ([instructions](systemd/README.md#upgrade-and-rollback)). Keep a verified previous archive and a separate backup of persistent data.

## Deployment boundary

- Run one Linux account per trust boundary. Anyone with access to the runtime socket controls workloads, logs, grants, and registry credentials. Keep the socket and state private, and never expose the socket over the network.
- Rootless containers share the host kernel through user namespaces, subordinate IDs, capability restrictions, seccomp, and delegated cgroups. Run trusted workloads; use separate hosts or VMs for mutually untrusted tenants. An independent isolation review is still outstanding.
- Treat build contexts, Dockerfiles, and images as executable code. Pin trusted digests, restrict network and resources, and keep secrets out of contexts, layers, build arguments, command lines, and logs.
- Ports bind loopback by default. Host binds need [explicit grants](systemd/README.md#host-access-for-embedded-services); prefer narrow read-only grants. Assume a container controls anything in a writable directory.
- The macOS guest keeps images, logs, and volumes. Treat its disk, shared project files, and commands in the same VM as belonging to the same user.
- Preserve quarantined task records and follow the [recovery guidance](systemd/README.md#troubleshooting). If a command outcome is unknown, check its effects before retrying.