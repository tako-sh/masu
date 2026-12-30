# Security policy

## Report a problem privately

Use [GitHub’s private vulnerability reporting form](https://github.com/tako-sh/roka/security/advisories/new) to contact the maintainers. If the form is unavailable, email [the organization’s security contact](mailto:security@tako.sh). Please keep sensitive reports out of public issues and pull requests.

Include the affected version or commit, operating system, architecture, installation method, expected behavior and impact. Remove credentials, environment values, private image names and customer data from logs and examples. The maintainers can request additional details privately.

## Supported versions

Before the first release, fixes land on `master`. After release, use the latest patch of the current minor version. Upgrade the CLI, supervisor and launcher together using the [installation instructions](systemd/README.md#upgrade-and-rollback). Keep a verified previous archive and a separate backup of persistent data.

## Deployment boundary

- Use a separate Linux account per trust boundary. Anyone with access to that account or its runtime socket can control its workloads, read logs, use granted host directories and exercise registry permissions. Keep the socket and state directories private. Never expose the socket as a network service.
- Rootless containers share the host kernel. Roka uses user namespaces, subordinate IDs, capability restrictions, a seccomp policy and delegated cgroups. Run trusted workloads. For mutually untrusted tenants use separate isolated hosts or VMs. Independent review of the isolation model remains outstanding.
- Build contexts, Dockerfiles and images can contain executable code. Review their sources, pin trusted digests and restrict network access and resource usage as appropriate. Keep secrets out of build contexts, image layers, build arguments, command lines and logs.
- Published ports default to loopback. Host bind mounts require [explicit grants](systemd/README.md#host-access-for-embedded-services). Prefer narrow read-only grants. Treat writable directories as data the container can change or delete.
- On macOS the Linux guest retains images, logs and volumes. Treat the VM disk, shared project files and all commands run in the same VM as belonging to the same user.

If `roka doctor` reports quarantined tasks, preserve the records and follow the [recovery guidance](systemd/README.md#troubleshooting) before cleaning up. If a command outcome is unknown, check its effects before retrying.
