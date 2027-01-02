# Contributing to Roka

Read [SECURITY.md](SECURITY.md) first. Install [mise](https://mise.jdx.dev/); on Linux, also install the [native build dependencies](systemd/README.md#prerequisites).

```sh
mise install
mise exec -- hk check --all
```

`hk.pkl` defines the staged checks: rustfmt, Clippy, tests, Ruff, and the macOS benchmark tests. `mise.toml` has `fmt`, `lint`, `test`, `build`, and `ci`.

Some tests are ignored by default:

```sh
cargo test --locked --test registries -- --ignored
cargo test -p roka-run --test filter_equivalence -- --ignored  # needs z3
```

Code map: [CLI](src) · [Compose](crates/roka-compose) · [builder](crates/roka-builder) · [OCI service/client](crates/roka-oci) · [launcher](crates/roka-run).

## Release checklist

1. Bump `workspace.package.version` and all pinned Roka dependencies in `Cargo.toml`. Refresh `Cargo.lock` with `cargo check --workspace` on Linux or `cargo check -p roka` on macOS. Commit both files and push to `master`.
2. Wait for [CI](https://github.com/tako-sh/roka/actions/workflows/ci.yml) to pass on that version commit. If package credentials have expired, rerun CI for the commit.
3. Tag the tested commit with `git tag vVERSION COMMIT` and push it with `git push origin vVERSION`. The [Release workflow](https://github.com/tako-sh/roka/actions/workflows/release.yml) signs and notarizes the macOS binaries, verifies the packages, and publishes to crates.io and GitHub. If it stops halfway, rerun the failed jobs.