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

Code map: [CLI](src) · [builder](crates/roka-builder) · [OCI service/client](crates/roka-oci) · [launcher](crates/roka-run).

## Release checklist

1. Bump `workspace.package.version` and both pinned Roka dependencies in `Cargo.toml`; run `cargo check --workspace`; commit to `master`.
2. Wait for CI. Run [Release](https://github.com/tako-sh/roka/actions/workflows/release.yml) manually on the same revision to verify packages without publishing; rerun CI if artifacts expired.
3. Restrict the `release` environment to `v*` tags with secrets `CARGO_REGISTRY_TOKEN`, `APPLE_DEVELOPER_ID_P12_BASE64`, `APPLE_DEVELOPER_ID_P12_PASSWORD`, `APPLE_NOTARY_KEY_P8_BASE64`, `APPLE_NOTARY_KEY_ID`, `APPLE_NOTARY_ISSUER_ID` (see `release.yml`).
4. Rehearse with tag `vVERSION-check.COMMIT` (12 lowercase hex chars). Push `vVERSION` to publish from one successful `master` CI run; rerun failed jobs if interrupted.
