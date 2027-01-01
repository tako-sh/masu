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

fn archive() -> Result<Vec<u8>> {
    let mut tar = tar::Builder::new(Vec::new());
    for name in ["keep", "omit"] {
        let mut header = tar::Header::new_ustar();
        header.set_size(4);
        header.set_mode(0o644);
        tar.append_data(&mut header, name, &b"data"[..])?;
    }
    Ok(tar.into_inner()?)
}

#[tokio::test]
async fn add_controls_local_extraction_and_filters_archived_and_inline_files() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let opts = options(dir.path())?;
    let bytes = archive()?;
    fs::write(opts.context.join("files.tar"), &bytes)?;
    fs::write(
        opts.context.join("Dockerfile"),
        "FROM scratch\n\
         ADD --link --exclude=omit files.tar /app/\n\
         ADD --unpack=false files.tar /original.tar\n\
         COPY --exclude=omit <<omit <<keep /inline/\nignored\nomit\ninline\nkeep\n",
    )?;
    let root = dir.path().join("root");
    build(opts).await?.materialize_rootfs(&root)?;
    assert_eq!(fs::read(root.join("original.tar"))?, bytes);
    assert_eq!(fs::read(root.join("app/keep"))?, b"data");
    assert_eq!(fs::read(root.join("inline/keep"))?, b"inline\n");
    assert!(!root.join("app/omit").exists());
    assert!(!root.join("inline/omit").exists());
    Ok(())
}

#[tokio::test]
async fn add_respects_ignored_logical_archive_paths_before_unpacking() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let opts = options(dir.path())?;
    fs::create_dir(opts.context.join("real"))?;
    fs::write(opts.context.join("real/files.tar"), archive()?)?;
    symlink("real", opts.context.join("alias"))?;
    fs::write(opts.context.join(".dockerignore"), "alias/files.tar\n")?;
    fs::write(opts.context.join("marker"), "ok")?;
    fs::write(
        opts.context.join("Dockerfile"),
        "FROM scratch\nADD --exclude=omit marker alias/files.tar /app/\n",
    )?;
    let root = dir.path().join("root");
    build(opts).await?.materialize_rootfs(&root)?;
    assert_eq!(fs::read(root.join("app/marker"))?, b"ok");
    assert_eq!(fs::read_dir(root.join("app"))?.count(), 1);
    Ok(())
}

#[tokio::test]
async fn parents_keeps_logical_paths_and_distinguishes_stage_cache_entries() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir()?;
    let opts = options(dir.path())?;
    for folder in ["left", "right"] {
        let src = opts.context.join("src").join(folder);
        fs::create_dir_all(&src)?;
        fs::write(src.join("item"), folder)?;
        fs::write(src.join("hidden"), "ignored")?;
    }
    fs::write(opts.context.join(".dockerignore"), "src/*/hidden\n")?;
    symlink("src", opts.context.join("alias"))?;
    fs::set_permissions(
        opts.context.join("src/left"),
        fs::Permissions::from_mode(0o751),
    )?;
    for (i, parents) in [false, true, false].into_iter().enumerate() {
        fs::write(
            opts.context.join("Dockerfile"),
            format!(
                "FROM scratch AS src\n\
             COPY --parents src/*/item /work/\n\
             COPY src/left/item /git@config\n\
             FROM scratch\n\
             ARG KEEP={parents}\n\
             COPY --from=src --parents=$KEEP /work/./src/left/item /out/\n\
             COPY --link --parents --from=src /work/src/./*/item /both\n\
             COPY --parents src/left alias/right/item /local/\n\
             COPY --parents --exclude=right/item src/./*/item /filtered/\n\
             COPY --from=src git@config /config\n"
            ),
        )?;
        let root = dir.path().join(format!("root-{i}"));
        build(opts.clone()).await?.materialize_rootfs(&root)?;
        assert_eq!(root.join("out/item").exists(), !parents);
        assert_eq!(root.join("out/src/left/item").exists(), parents);
        assert_eq!(fs::read(root.join("both/left/item"))?, b"left");
        assert_eq!(fs::read(root.join("both/right/item"))?, b"right");
        assert_eq!(fs::read(root.join("local/alias/right/item"))?, b"right");
        assert_eq!(fs::read(root.join("local/src/left/item"))?, b"left");
        assert!(!root.join("local/src/left/hidden").exists());
        assert_eq!(
            fs::metadata(root.join("both/left"))?.permissions().mode() & 0o777,
            0o751
        );
        assert_eq!(fs::read(root.join("filtered/left/item"))?, b"left");
        assert!(!root.join("filtered/right").exists());
        assert_eq!(fs::read(root.join("config"))?, b"left");
    }
    Ok(())
}

#[tokio::test]
async fn multiple_args_expand_in_order_and_follow_stage_scope() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut opts = options(dir.path())?;
    opts.build_args.insert("INPUT".into(), "x EXTRA=yes".into());
    fs::write(
        opts.context.join("Dockerfile"),
        r#"ARG BASE=scratch PREFIX="hello world" PRIVATE=hidden
FROM $BASE AS parent
ARG PREFIX INPUT=unused FULL="$PREFIX: $INPUT" EMPTY=
FROM parent
ARG INHERITED="$FULL" PREFIX=child COMBINED="$PREFIX $INHERITED"
LABEL value="$COMBINED" empty=${EMPTY-missing} private=${PRIVATE-missing} extra=${EXTRA-missing}
"#,
    )?;
    let image = build(opts).await?;
    let labels = &image.config["config"]["Labels"];
    assert_eq!(labels["value"], "child hello world: x EXTRA=yes");
    assert_eq!(labels["empty"], "");
    assert_eq!(labels["private"], "missing");
    assert_eq!(labels["extra"], "missing");
    Ok(())
}

#[tokio::test]
async fn onbuild_heredocs_expand_only_when_triggered() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let opts = options(dir.path())?;
    fs::write(
        opts.context.join("Dockerfile"),
        "FROM scratch AS base\n\
         ONBUILD ENV MSG=from-child\n\
         ONBUILD COPY <<text <<'literal' /docs/\n$MSG\ntext\n$MSG\nliteral\n\
         FROM base\n",
    )?;
    let root = dir.path().join("root");
    let image = build(opts).await?;
    assert!(image.config["config"].get("OnBuild").is_none());
    image.materialize_rootfs(&root)?;
    assert_eq!(fs::read(root.join("docs/text"))?, b"from-child\n");
    assert_eq!(fs::read(root.join("docs/literal"))?, b"$MSG\n");
    Ok(())
}

#[tokio::test]
async fn remote_add_verifies_downloads_before_cache_reuse_and_unpacks_only_on_request() -> Result<()>
{
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let dir = tempfile::tempdir()?;
    let opts = options(dir.path())?;
    let bytes = archive()?;
    let digest = hex::encode(Sha256::digest(&bytes));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let body = bytes.clone();
    let server = tokio::spawn(async move {
        for content in [&body[..], &body, &body, &body, b"changed"] {
            let (mut conn, _) = listener.accept().await?;
            let mut lines = BufReader::new(&mut conn).lines();
            while let Some(line) = lines.next_line().await? {
                if line.is_empty() {
                    break;
                }
            }
            conn.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                    content.len()
                )
                .as_bytes(),
            )
            .await?;
            conn.write_all(content).await?;
        }
        std::io::Result::Ok(())
    });
    fs::write(
        opts.context.join("Dockerfile"),
        format!(
            "FROM scratch\nARG HASH=sha256:{digest}\nARG URL=http://{address}/my%20package.tar?version=1\n\
         ADD --link --checksum=$HASH $URL /archives/\n\
         ADD --unpack --checksum=$HASH --exclude=omit $URL /data/\n"
        ),
    )?;
    let root = dir.path().join("root");
    let first = build(opts.clone()).await?;
    first.materialize_rootfs(&root)?;
    let path = root.join("archives/my package.tar");
    assert_eq!(fs::read(&path)?, bytes);
    assert_eq!(fs::metadata(path)?.permissions().mode() & 0o777, 0o600);
    assert_eq!(fs::read(root.join("data/keep"))?, b"data");
    assert!(!root.join("data/omit").exists());
    assert_eq!(first.config_id, build(opts.clone()).await?.config_id);
    let error = build(opts).await.unwrap_err();
    assert!(error.to_string().contains("--checksum mismatch"), "{error}");
    server.await.unwrap()?;
    Ok(())
}

#[tokio::test]
async fn copy_and_add_reject_misplaced_or_invalid_flags_before_downloading() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let opts = options(dir.path())?;
    for instruction in [
        "ADD --parents file /dest",
        "COPY --unpack file /dest",
        "COPY --checksum=bad file /dest",
        "ADD --checksum=bad file /dest",
        "ADD --checksum=bad https://example.org/a https://example.org/b /dest/",
        "ADD --unpack=typo file /dest",
        "COPY --parents=typo file /dest",
    ] {
        fs::write(
            opts.context.join("Dockerfile"),
            format!("FROM scratch\n{instruction}\n"),
        )?;
        let error = build(opts.clone()).await.unwrap_err();
        assert!(!error.is_unsupported(), "{error}");
        let msg = error.to_string();
        assert!(msg.contains("line 2") && msg.contains("--"), "{msg}");
    }
    Ok(())
}
