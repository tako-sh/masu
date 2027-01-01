# Contributing to Roka

Read [SECURITY.md](SECURITY.md). Install [mise](https://mise.jdx.dev/); on Linux also install the [native build dependencies](systemd/README.md#prerequisites).

```sh
mise install
mise exec -- hk check --all
```

`hk.pkl` defines staged checks (rustfmt, Clippy, tests, Ruff, macOS benchmark tests). `mise.toml` defines `fmt`, `lint`, `test`, `build`, `ci`. Optional ignored tests:

```sh
cargo test --locked --test registries -- --ignored
cargo test -p roka-run --test filter_equivalence -- --ignored  # needs z3
```

Code map: [CLI](src) · [Compose](crates/roka-compose) · [builder](crates/roka-builder) · [OCI service/client](crates/roka-oci) · [launcher](crates/roka-run).

## Release checklist

1. Update `workspace.package.version` and all pinned Roka dependencies in `Cargo.toml`. Refresh `Cargo.lock` with `cargo check --workspace` on Linux or `cargo check -p roka` on macOS. Commit both files and push to `master`.
2. Wait for [CI](https://github.com/tako-sh/roka/actions/workflows/ci.yml) to pass on the version commit. If the packages have expired, rerun CI for that commit.
3. Tag the tested commit with `git tag vVERSION COMMIT` and push it with `git push origin vVERSION`. The [Release workflow](https://github.com/tako-sh/roka/actions/workflows/release.yml) signs and notarizes the macOS binaries, verifies the packages and publishes to crates.io and GitHub. If interrupted, rerun the failed jobs.
