use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;

use roka_builder::{BuildOptions, Result, build};

fn options(dir: &Path) -> Result<BuildOptions> {
    let mut opts = BuildOptions::new(dir.join("context"));
    fs::create_dir(&opts.context)?;
    opts.store = Some(dir.join("store"));
    Ok(opts)
}

#[tokio::test]
async fn repeatable_excludes_are_relative_to_the_source_and_respect_dockerignore() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let opts = options(dir.path())?;
    let src = opts.context.join("src");
    fs::create_dir_all(src.join("logs"))?;
    fs::create_dir_all(src.join("out"))?;
    for path in [
        "keep",
        "hidden",
        "logs/skip.log",
        "logs/keep",
        "skip this",
        "#file",
        "out/saved",
        "out/omit",
    ] {
        fs::write(src.join(path), path)?;
    }
    fs::write(
        opts.context.join(".dockerignore"),
        "src/hidden\n!src/logs/skip.log\n",
    )?;
    fs::write(
        opts.context.join("Dockerfile"),
        r#"FROM scratch
ARG EXT=log
COPY --link --exclude="skip this" --exclude=#file --exclude=**/*.$EXT --exclude=out --exclude=!out/saved --exclude=!hidden ["src/", "/app/"]
"#,
    )?;
    let image = build(opts.clone()).await?;
    let root = dir.path().join("root");
    image.materialize_rootfs(&root)?;
    for name in ["keep", "logs/keep", "out/saved"] {
        assert_eq!(fs::read_to_string(root.join("app").join(name))?, name);
    }
    for name in ["hidden", "logs/skip.log", "out/omit", "skip this", "#file"] {
        assert!(!root.join("app").join(name).exists(), "{name}");
    }
    fs::write(src.join("logs/skip.log"), b"excluded edit")?;
    assert_eq!(image.layers, build(opts).await?.layers);
    Ok(())
}

#[tokio::test]
async fn recursive_copy_applies_dockerignore_at_zero_and_nested_depths() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let opts = options(dir.path())?;
    let src = opts.context.join("src");
    fs::create_dir_all(src.join("nested"))?;
    for name in ["keep.txt", "omit.txt", "nested/also.txt"] {
        fs::write(src.join(name), name)?;
    }
    fs::write(
        opts.context.join("Dockerfile"),
        "FROM scratch\nCOPY src/**/*.txt /out/\n",
    )?;
    for (case, rules) in [
        ("exclude", "src/omit.txt\n"),
        ("include", "src/*\n!src/keep.txt\n!src/nested/also.txt\n"),
    ] {
        fs::write(opts.context.join(".dockerignore"), rules)?;
        let root = dir.path().join(case);
        build(opts.clone()).await?.materialize_rootfs(&root)?;
        assert!(!root.join("out/omit.txt").exists());
        assert_eq!(fs::read(root.join("out/keep.txt"))?, b"keep.txt");
        assert_eq!(fs::read(root.join("out/also.txt"))?, b"nested/also.txt");
    }
    Ok(())
}

#[tokio::test]
async fn wildcard_and_local_add_filter_sources_without_affecting_later_copies() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let opts = options(dir.path())?;
    let src = opts.context.join("src");
    fs::create_dir(&src)?;
    for name in ["home.md", "home.txt", "home.html"] {
        fs::write(src.join(name), name)?;
    }
    fs::write(
        opts.context.join("Dockerfile"),
        "FROM scratch\nCOPY --exclude=*.md --exclude=*.txt src/hom* /web/\nADD --exclude=*.html src /docs/\nCOPY src/ /all/\n",
    )?;
    let root = dir.path().join("root");
    build(opts).await?.materialize_rootfs(&root)?;
    assert_eq!(fs::read_dir(root.join("web"))?.count(), 1);
    assert_eq!(fs::read(root.join("web/home.html"))?, b"home.html");
    assert_eq!(fs::read_dir(root.join("docs"))?.count(), 2);
    assert!(!root.join("docs/home.html").exists());
    assert_eq!(fs::read_dir(root.join("all"))?.count(), 3);
    Ok(())
}

#[tokio::test]
async fn filtered_stage_copy_cache_tracks_expanded_rules_in_order() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let opts = options(dir.path())?;
    let src = opts.context.join("src");
    fs::create_dir(&src)?;
    fs::write(src.join("a"), b"a")?;
    fs::write(src.join("b"), b"b")?;
    for (index, (flags, expected)) in [
        ("", vec!["a", "b"]),
        ("--exclude=$OMIT", vec!["b"]),
        ("--exclude=b", vec!["a"]),
        ("--exclude=* --exclude=!a", vec!["a"]),
        ("--exclude=!a --exclude=*", vec![]),
        ("--exclude=$OMIT", vec!["b"]),
    ]
    .into_iter()
    .enumerate()
    {
        fs::write(
            opts.context.join("Dockerfile"),
            format!(
                "FROM scratch AS stage\nCOPY src/ /tree/\nFROM scratch\nARG OMIT=a\nCOPY --link {flags} --from=stage /tree/ /app/\n"
            ),
        )?;
        let root = dir.path().join(format!("root-{index}"));
        build(opts.clone()).await?.materialize_rootfs(&root)?;
        let app = root.join("app");
        assert_eq!(fs::read_dir(&app)?.count(), expected.len(), "{flags}");
        for name in expected {
            assert_eq!(fs::read_to_string(app.join(name))?, name);
        }
    }
    Ok(())
}

#[tokio::test]
async fn stage_copy_reuses_only_identical_selected_content() -> Result<()> {
    use std::os::unix::fs::MetadataExt;

    let dir = tempfile::tempdir()?;
    let mut opts = options(dir.path())?;
    let data = opts.context.join("data");
    let other = opts.context.join("other");
    fs::write(&data, vec![1; 160 * 1024])?;
    fs::write(&other, b"one")?;
    fs::write(
        opts.context.join("Dockerfile"),
        "FROM scratch AS src\nCOPY data other /src/\nFROM scratch\nCOPY --from=src /src/data /out\n",
    )?;
    let first = build(opts.clone()).await?;
    let blob = first.blob_path(&first.layers[0].digest);
    let original = fs::File::open(&blob)?;
    fs::write(&other, b"two")?;
    let second = build(opts.clone()).await?;
    assert_eq!(first.config_id, second.config_id);
    // A re-encode would atomically replace the inode even for identical bytes.
    assert_eq!(original.metadata()?.ino(), blob.metadata()?.ino());

    fs::write(&blob, vec![0; first.layers[0].size as usize])?;
    fs::write(&other, b"new")?;
    let repaired = build(opts.clone()).await?;
    assert_eq!(first.layers, repaired.layers);
    assert!(repaired.store.verify_blob(&repaired.layers[0]));

    let time = data.metadata()?.modified()?;
    fs::write(&data, vec![2; 160 * 1024])?;
    fs::File::open(&data)?.set_modified(time)?;
    let edited = build(opts.clone()).await?;
    assert_ne!(first.config_id, edited.config_id);
    opts.no_cache = true;
    assert_eq!(edited.config_id, build(opts).await?.config_id);
    Ok(())
}

#[tokio::test]
async fn named_context_filters_use_logical_paths_across_symlinks() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut opts = options(dir.path())?;
    let extra = dir.path().join("extra");
    fs::create_dir_all(extra.join("real/sub"))?;
    symlink("real", extra.join("alias"))?;
    for name in ["keep", "ignored", "filtered"] {
        fs::write(extra.join("real/sub").join(name), name)?;
    }
    fs::write(extra.join(".dockerignore"), "alias/sub/ignored\n")?;
    opts.named_contexts.insert("extra".into(), extra);
    fs::write(
        opts.context.join("Dockerfile"),
        "FROM scratch\nCOPY --from=extra --exclude=sub/filtered /alias /out/\n",
    )?;
    let root = dir.path().join("root");
    build(opts).await?.materialize_rootfs(&root)?;
    assert_eq!(fs::read_dir(root.join("out/sub"))?.count(), 1);
    assert_eq!(fs::read(root.join("out/sub/keep"))?, b"keep");
    Ok(())
}

#[tokio::test]
async fn invalid_excludes_reject_the_instruction_even_on_a_warm_build() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let opts = options(dir.path())?;
    fs::write(opts.context.join("file"), b"hello")?;
    fs::write(
        opts.context.join("Dockerfile"),
        "FROM scratch\nCOPY file /file\n",
    )?;
    build(opts.clone()).await?;
    for flag in [
        "--exclude",
        "--exclude=",
        "--exclude=!",
        "--exclude=[bad",
        "--exclude=[]",
        "--exclude=../a",
        "--exclude=$UNSET",
    ] {
        fs::write(
            opts.context.join("Dockerfile"),
            format!("FROM scratch\nCOPY {flag} file /file\n"),
        )?;
        let error = build(opts.clone()).await.unwrap_err();
        assert!(!error.is_unsupported(), "{flag}");
        let message = error.to_string();
        assert!(
            message.contains("--exclude") && message.contains("line 2"),
            "{message}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn unsupported_exclude_sources_are_never_silently_included() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let opts = options(dir.path())?;
    let mut archive = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_ustar();
    header.set_size(4);
    header.set_mode(0o644);
    archive.append_data(&mut header, "omit", &b"data"[..])?;
    fs::write(opts.context.join("files.tar"), archive.into_inner()?)?;
    for instruction in [
        "ADD --exclude=omit files.tar /app/",
        "COPY --exclude=omit <<omit /app/\ninline\nomit",
    ] {
        fs::write(
            opts.context.join("Dockerfile"),
            format!("FROM scratch\n{instruction}\n"),
        )?;
        let error = build(opts.clone()).await.unwrap_err();
        assert!(error.is_unsupported(), "{error}");
        assert!(error.to_string().contains("--exclude"), "{error}");
    }
    Ok(())
}
