use std::fs;
use std::os::unix::fs::PermissionsExt;

use roka_builder::{BuildOptions, Result, build};

#[tokio::test]
async fn symbolic_chmod_applies_per_entry_and_keys_expanded_stage_copies() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut opts = BuildOptions::new(dir.path().join("context"));
    opts.store = Some(dir.path().join("store"));
    let src = opts.context.join("src");
    fs::create_dir_all(src.join("sub"))?;
    for (name, mode) in [("data", 0o600), ("binary", 0o700)] {
        let file = src.join(name);
        fs::write(&file, name)?;
        fs::set_permissions(file, fs::Permissions::from_mode(mode))?;
    }
    fs::write(
        opts.context.join("Dockerfile"),
        "FROM scratch AS source\n\
         ADD --chmod=u=rwX,go=rX src /src/\n\
         FROM scratch\n\
         ARG MODE\n\
         COPY --chmod=0700 src /existing/\n\
         COPY --chmod=a+rwx src /existing/\n\
         COPY --link --from=source --chmod=$MODE /src/ /app/\n",
    )?;
    for (mode, data, binary) in [("g+w", 0o664, 0o775), ("+x", 0o755, 0o755)] {
        opts.build_args.insert("MODE".into(), mode.into());
        let root = dir.path().join(mode);
        build(opts.clone()).await?.materialize_rootfs(&root)?;
        for (path, expected) in [("app", 0o755), ("existing", 0o700), ("existing/sub", 0o777)] {
            let meta = fs::metadata(root.join(path))?;
            assert_eq!(meta.permissions().mode() & 0o7777, expected, "{path}");
        }
        for (name, expected) in [("data", data), ("binary", binary)] {
            let meta = fs::metadata(root.join("app").join(name))?;
            assert_eq!(
                meta.permissions().mode() & 0o7777,
                expected,
                "{mode} {name}"
            );
        }
    }
    opts.build_args.insert("MODE".into(), "u+z".into());
    let error = build(opts).await.unwrap_err();
    assert!(error.to_string().contains("--chmod"), "{error}");
    Ok(())
}
