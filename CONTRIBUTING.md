# Contributing to Roka

Read the [security policy](SECURITY.md) for private reporting and the isolation assumptions behind the runtime.

Install [mise](https://mise.jdx.dev/). On Linux, also install the [native build dependencies](systemd/README.md#prerequisites). From the repo root, install Rust, Python, Ruff and the Git hooks, then check the whole repo.

```sh
mise install
mise exec -- hk check --all
```

hk runs rustfmt, Clippy and Rust tests on staged Rust or build changes. These cover the workspace on Linux and the native CLI on macOS. Ruff checks staged Python files. Changes to the macOS benchmark or its tests also run the Python unit tests without a VM.

Use `mise run fmt` to format Rust and `mise run lint` to check Rust and Python. On Linux, `mise run build` builds release binaries and `mise run ci` also runs the tests and a crates.io dry run.

Run `cargo test --locked --test registries -- --ignored` on Linux to test public pulls from ECR Public, GHCR, Docker Hub and GCR. Each test uses an empty Docker config and a temporary store. These checks only read from the registries.

CI also checks that the optimized seccomp filter matches libseccomp for every input. To run it locally, install `z3` and run `cargo test -p roka-run --test filter_equivalence -- --ignored`.

[CLI](src) · [Builder](crates/roka-builder) · [OCI service and client](crates/roka-oci) · [Linux launcher](crates/roka-run)

## Release checklist

All four crates share a version. Bump `workspace.package.version` and the two pinned Roka dependencies in `Cargo.toml`. Run `cargo check --workspace` to update `Cargo.lock`, then commit to `master`.

Wait for [CI](https://github.com/tako-sh/roka/actions/workflows/ci.yml) to pass on that commit. CI keeps the tested Linux packages, macOS host and Linux guest for 14 days. Run [Release](https://github.com/tako-sh/roka/actions/workflows/release.yml) manually on the same revision to verify the downloads, checksums and macOS packaging without signing or publishing. If any artifacts expire, rerun the original CI run for that commit.

Restrict the GitHub `release` environment to `v*` tags and add these secrets.

| Secret | Value |
| --- | --- |
| `CARGO_REGISTRY_TOKEN` | Publish access to all four crates |
| `APPLE_DEVELOPER_ID_P12_BASE64` | Base64 of a Developer ID Application certificate and its private key exported together as a P12 file |
| `APPLE_DEVELOPER_ID_P12_PASSWORD` | P12 export password |
| `APPLE_NOTARY_KEY_P8_BASE64` | Base64 of the App Store Connect team API key file (`.p8`) |
| `APPLE_NOTARY_KEY_ID` | API key ID |
| `APPLE_NOTARY_ISSUER_ID` | Team API issuer ID |

To rehearse signing without publishing, push a public tag of the form `vVERSION-check.COMMIT` with the first 12 lowercase hex digits of the tested commit. The workflow verifies both parts against the checkout, signs the Linux archives, signs and notarizes the Mac binaries, and uploads a `signing-check` Actions artifact for seven days. The crates.io and GitHub publication jobs require the exact version tag and are skipped for rehearsals.

Push a matching tag such as `v0.1.0` to publish. Release takes all four inputs from one successful `master` CI run for the tagged commit. It signs the Linux archives with Packslip, signs and notarizes both Mac executables, and attests the assembled Mac archive. It then publishes the crates and GitHub release. If publishing stops midway, rerun failed jobs on the same tag.
