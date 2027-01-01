#![cfg(target_os = "linux")]

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs as unix_fs;
use std::path::Path;

use roka_builder::{
    BuildOptions, Platform, build, export_bundle, export_docker_archive, export_oci_layout,
};
use serde_json::Value;

fn options(context: &Path, store: &Path) -> BuildOptions {
    let mut opts = BuildOptions::new(context);
    opts.platform = Platform::parse("linux/arm64").unwrap();
    opts.store = Some(store.to_path_buf());
    opts
}

type LayerEntry = (String, u32, u64, u64, String, Option<String>);
type Bundle = (Value, BTreeMap<String, Vec<u8>>, Vec<LayerEntry>);

fn read_bundle(path: &Path) -> Bundle {
    let mut archive = tar::Archive::new(File::open(path).unwrap());
    let mut files = BTreeMap::new();
    let mut contents = BTreeMap::new();
    let mut layer_entries = Vec::new();
    let mut manifest = None;
    for entry in archive.entries().unwrap() {
        let mut entry = entry.unwrap();
        let name = entry.path().unwrap().to_string_lossy().into_owned();
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes).unwrap();
        if name == "manifest.json" {
            manifest = Some(serde_json::from_slice::<Value>(&bytes).unwrap());
        }
        if name == "config.json" {
            files.insert(name.clone(), bytes.clone());
        }
        if name.starts_with("layers/") {
            files.insert(name.clone(), bytes.clone());
            let decoder = zstd::stream::read::Decoder::new(&bytes[..]).unwrap();
            let mut layer = tar::Archive::new(decoder);
            for item in layer.entries().unwrap() {
                let item = item.unwrap();
                let path = item.path().unwrap().to_string_lossy().into_owned();
                let header = item.header().clone();
                let mut data = Vec::new();
                if item.size() > 0 {
                    item.take(1024 * 1024).read_to_end(&mut data).unwrap();
                }
                let link = header
                    .link_name()
                    .ok()
                    .flatten()
                    .map(|l| l.to_string_lossy().into_owned());
                layer_entries.push((
                    path.clone(),
                    header.mode().unwrap_or(0),
                    header.uid().unwrap_or(0),
                    header.gid().unwrap_or(0),
                    link.unwrap_or_default(),
                    Some(String::from_utf8_lossy(&data).into_owned()),
                ));
                contents.insert(path, data);
            }
        }
    }
    let manifest = manifest.expect("manifest.json in bundle");
    assert!(manifest.is_array());
    assert_eq!(manifest[0]["Config"], "config.json");
    assert_eq!(manifest[0]["RepoTags"], serde_json::json!([]));
    (manifest, files, layer_entries)
}

#[test]
fn helper_preserves_feature_errors_and_honors_trace_setting() {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("project");
    fs::create_dir_all(&context).unwrap();
    let request = dir.path().join("request.json");
    let store = dir.path().join("store");
    let opts = options(&context, &store);
    // Keep the parent's lease alive across helper invocations.
    fs::create_dir_all(store.join("leases")).unwrap();
    let lease = File::create(store.join("leases/parent")).unwrap();
    lease.lock_shared().unwrap();
    fs::write(&request, serde_json::to_vec(&(opts, "parent")).unwrap()).unwrap();

    for (instruction, trace, unsupported) in [
        (
            "ADD --keep-git-dir https://example.com/src.git /src/",
            "0",
            true,
        ),
        ("RUN --mount=type=ssh true", "0", true),
        ("ONBUILD FROM scratch", "1", false),
        ("RUN --network=typo true", "1", false),
        ("TYPO abc", "1", false),
        (r#"RUN ["unsupported COPY flag"]"#, "1", false),
    ] {
        fs::write(
            context.join("Dockerfile"),
            format!("FROM scratch\n{instruction}\n"),
        )
        .unwrap();
        let response = dir.path().join(format!("response-{trace}.json"));
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_roka"))
            .arg("__roka-builder-helper")
            .arg(&request)
            .arg(&response)
            .env("ROKA_BUILDER_TRACE", trace)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(stderr.contains("[trace]"), trace == "1", "{stderr}");
        let result: roka_builder::Result<roka_builder::BuiltImage> =
            serde_json::from_slice(&fs::read(response).unwrap()).unwrap();
        let error = result.unwrap_err();
        assert_eq!(error.is_unsupported(), unsupported, "{error}");
        assert!(
            error.to_string().starts_with("Dockerfile line 2:"),
            "{error}"
        );
    }
}

#[tokio::test]
async fn scratch_multistage_copy_semantics_and_bundle_layout() {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("project");
    let store = dir.path().join("store");
    fs::create_dir_all(context.join("dir")).unwrap();
    fs::write(context.join("a.txt"), b"alpha").unwrap();
    fs::write(context.join("dir/b.txt"), b"beta").unwrap();
    fs::write(context.join("ignored.txt"), b"secret").unwrap();
    fs::write(context.join(".dockerignore"), b"ignored.txt\n").unwrap();
    unix_fs::symlink("a.txt", context.join("link")).unwrap();
    fs::write(
        context.join("Dockerfile"),
        r#"FROM scratch AS build
ENV A=1
ARG WHO=world
WORKDIR /work
COPY --chmod=0755 a.txt ./dir/ ./
COPY --chown=1234:5678 link /links/
LABEL who=$WHO
FROM build AS final
COPY --from=build --chown=42:43 /work/ /app/
WORKDIR /app
ENV B="$A-two"
EXPOSE 8080
VOLUME /data
CMD ["/app/a.txt"]
"#,
    )
    .unwrap();
    let mut opts = options(&context, &store);
    opts.build_args.insert("WHO".into(), "roka".into());
    let image = build(opts).await.unwrap();
    let config: Value = serde_json::from_slice(&image.config_bytes).unwrap();
    assert_eq!(config["architecture"], "arm64");
    assert_eq!(config["os"], "linux");
    assert_eq!(config["config"]["WorkingDir"], "/app");
    assert_eq!(config["config"]["Labels"]["who"], "roka");
    assert_eq!(config["config"]["Cmd"], serde_json::json!(["/app/a.txt"]));
    assert_eq!(config["config"]["Volume"], Value::Null);
    assert_eq!(config["config"]["Volumes"]["/data"], serde_json::json!({}));
    assert_eq!(
        config["config"]["ExposedPorts"]["8080/tcp"],
        serde_json::json!({})
    );
    let env = config["config"]["Env"].as_array().unwrap();
    assert!(env.iter().any(|v| v == "A=1"));
    assert!(env.iter().any(|v| v == "B=1-two"));
    let diff_ids = config["rootfs"]["diff_ids"].as_array().unwrap();
    assert_eq!(diff_ids.len(), image.layers.len());
    assert_eq!(diff_ids.len(), 4);
    assert_eq!(image.layers.len(), 4);
    // Ownership and mode overrides survive COPY --chown/--chmod.
    let bundle_dir = dir.path().join("staging");
    let bundle = export_bundle(&image, &bundle_dir).unwrap();
    let (_, files, entries) = read_bundle(&bundle);
    assert!(files.contains_key("config.json"));
    assert!(files.contains_key("layers/0.tar"));
    assert_eq!(files["config.json"], image.config_bytes);
    let app_file = entries.iter().find(|e| e.0 == "app/a.txt").unwrap();
    assert_eq!(app_file.1 & 0o777, 0o755);
    assert_eq!((app_file.2, app_file.3), (42, 43));
    assert_eq!(app_file.5.as_deref(), Some("alpha"));
    let link = entries.iter().find(|e| e.0 == "links/link").unwrap();
    assert_eq!(link.4, "a.txt");
    assert_eq!((link.2, link.3), (1234, 5678));
    assert!(!entries.iter().any(|e| e.0.contains("ignored")));
    let beta = entries.iter().find(|e| e.0 == "app/b.txt").unwrap();
    assert_eq!(beta.5.as_deref(), Some("beta"));

    // The same bundle digits verify by config ID.
    assert!(
        bundle
            .file_name()
            .unwrap()
            .to_string_lossy()
            .ends_with(&format!(
                "{}.tar",
                image.config_id.strip_prefix("sha256:").unwrap()
            ))
    );

    let oci = dir.path().join("oci");
    export_oci_layout(&image, &oci, "example/test:1").unwrap();
    let index: Value = serde_json::from_slice(&fs::read(oci.join("index.json")).unwrap()).unwrap();
    assert_eq!(
        index["manifests"][0]["annotations"]["org.opencontainers.image.ref.name"],
        "example/test:1"
    );
    let docker = dir.path().join("image.tar");
    export_docker_archive(&image, &docker, &["example/test:1".into()]).unwrap();
    assert!(docker.is_file());

    // Determinism: a fresh store builds byte-identical layers/config IDs.
    let store2 = dir.path().join("store2");
    let mut opts2 = options(&context, &store2);
    opts2.build_args.insert("WHO".into(), "roka".into());
    let image2 = build(opts2).await.unwrap();
    assert_eq!(image.config_id, image2.config_id);
    assert_eq!(
        image.layers.iter().map(|l| &l.diff_id).collect::<Vec<_>>(),
        image2.layers.iter().map(|l| &l.diff_id).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn copy_rejects_non_utf8_names_in_every_directory_walk() {
    use std::os::unix::ffi::OsStrExt;
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("project");
    let store = dir.path().join("store");
    let src = context.join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("ok.txt"), "included").unwrap();
    let bad = src.join(std::ffi::OsStr::from_bytes(b"bad-\xff.txt"));
    for (pattern, ignore) in [
        ("src/", ""),
        ("src/*.txt", ""),
        ("src/**", ""),
        ("src/**/*.txt", ""),
        (".", "src/\n!src/ok.txt\n"),
    ] {
        fs::write(context.join(".dockerignore"), ignore).unwrap();
        fs::write(
            context.join("Dockerfile"),
            format!("FROM scratch\nCOPY {pattern} /app/\n"),
        )
        .unwrap();
        build(options(&context, &store)).await.unwrap();
        fs::write(&bad, "must not silently disappear").unwrap();
        for no_cache in [false, true] {
            let mut opts = options(&context, &store);
            opts.no_cache = no_cache;
            let error = build(opts).await.unwrap_err().to_string();
            assert!(
                error.contains("not UTF-8") && error.contains("bad-"),
                "{pattern}: {error}"
            );
        }
        fs::remove_file(&bad).unwrap();
    }
}

#[tokio::test]
async fn scratch_copy_checks_paths_and_subsequent_merge_conflicts() {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("context");
    fs::create_dir_all(context.join("src")).unwrap();
    fs::write(context.join("src/file"), b"data").unwrap();
    let recipe = context.join("Dockerfile");
    let opts = options(&context, &dir.path().join("store"));
    for dest in ["/.wh.foo".to_string(), format!("/{}", "a".repeat(256))] {
        fs::write(&recipe, format!("FROM scratch\nCOPY src/ {dest}\n")).unwrap();
        assert!(build(opts.clone()).await.is_err());
    }
    fs::write(
        &recipe,
        "FROM scratch\nCOPY src/ /tree/\nCOPY src/file /tree/file/child\n",
    )
    .unwrap();
    for no_cache in [false, true] {
        let mut opts = opts.clone();
        opts.no_cache = no_cache;
        let err = build(opts).await.unwrap_err().to_string();
        assert!(err.contains("line 3"), "{err}");
    }
}

#[tokio::test]
async fn copy_tracks_hardlinks_and_overlapping_inputs() {
    use std::os::unix::fs::MetadataExt;
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("project");
    let src = context.join("src");
    fs::create_dir_all(src.join("sub")).unwrap();
    fs::write(src.join("sub/file"), b"single").unwrap();
    fs::write(src.join("original"), b"linked").unwrap();
    fs::hard_link(src.join("original"), src.join("alias")).unwrap();
    fs::write(
        context.join("Dockerfile"),
        "FROM scratch\nCOPY src/ /single/\nCOPY src/ src/sub/ /multiple/\n",
    )
    .unwrap();
    let image = build(options(&context, &dir.path().join("store")))
        .await
        .unwrap();
    let out = dir.path().join("image");
    image.materialize_rootfs(&out).unwrap();
    let inode = |name: &str| fs::metadata(out.join(name)).unwrap().ino();
    assert_eq!(inode("single/alias"), inode("single/original"));
    assert_eq!(inode("multiple/file"), inode("multiple/sub/file"));
    assert_ne!(inode("multiple/file"), inode("single/sub/file"));
}

#[tokio::test]
async fn streamed_and_spilled_copies_produce_the_same_layer() {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("project");
    let store = dir.path().join("store");
    let src = context.join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(
        context.join("Dockerfile"),
        "FROM scratch\nCOPY src/ /app/\n",
    )
    .unwrap();
    let mut bytes = vec![42; 8 * 1024 * 1024 + 131_073];
    bytes[8 * 1024 * 1024 - 1] = 17;
    fs::write(src.join("data"), &bytes).unwrap();
    fs::hard_link(src.join("data"), src.join("link")).unwrap();
    fs::write(src.join("tail"), b"last bytes").unwrap();
    let image = build(options(&context, &store)).await.unwrap();
    let output = dir.path().join("out");
    image.materialize_rootfs(&output).unwrap();
    assert_eq!(fs::read(output.join("app/data")).unwrap(), bytes);
    assert_eq!(fs::read(output.join("app/link")).unwrap(), bytes);
    assert_eq!(fs::read(output.join("app/tail")).unwrap(), b"last bytes");
    let other = build(options(&context, &store)).await.unwrap();
    assert_eq!(image.config_id, other.config_id);
    assert_eq!(image.layers[0].digest, other.layers[0].digest);

    // A parent forces validation of the merge through the seekable tar
    // path. It must produce exactly the same compressed layer as streaming.
    fs::write(context.join("parent"), b"parent").unwrap();
    fs::write(
        context.join("Dockerfile"),
        "FROM scratch\nCOPY parent /parent\nCOPY src/ /app/\n",
    )
    .unwrap();
    let mut opts = options(&context, &store);
    let merged = build(opts.clone()).await.unwrap();
    assert_eq!(merged.layers[1], image.layers[0]);
    let output = dir.path().join("merged");
    merged.materialize_rootfs(&output).unwrap();
    assert_eq!(fs::read(output.join("app/link")).unwrap(), bytes);
    assert_eq!(fs::read(output.join("parent")).unwrap(), b"parent");

    // A late edit makes the replayed prefix itself exceed the 8 MiB
    // spill threshold. Neither length nor timestamps signal this edit.
    let tail = src.join("tail");
    let time = fs::metadata(&tail).unwrap().modified().unwrap();
    fs::write(&tail, b"more bytes").unwrap();
    File::open(&tail).unwrap().set_modified(time).unwrap();
    let edited = build(opts.clone()).await.unwrap();
    assert_ne!(merged.layers[1], edited.layers[1]);
    assert_eq!(build(opts.clone()).await.unwrap().layers, edited.layers);
    opts.no_cache = true;
    let fresh = build(opts).await.unwrap();
    assert_eq!(fresh.layers, edited.layers);
    assert_eq!(fresh.config_id, edited.config_id);
}

#[tokio::test]
async fn dockerignore_explicit_source_is_rejected_and_context_ignores_apply() {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("project");
    let store = dir.path().join("store");
    fs::create_dir_all(context.join("sub")).unwrap();
    fs::write(context.join("keep.txt"), b"keep").unwrap();
    fs::write(context.join("sub/secret.txt"), b"secret").unwrap();
    fs::write(
        context.join(".dockerignore"),
        b"*.txt\n!keep.txt\nsub/secret.txt\n",
    )
    .unwrap();
    fs::write(context.join("Dockerfile"), "FROM scratch\nCOPY . /root/\n").unwrap();
    let image = build(options(&context, &store)).await.unwrap();
    let staging = dir.path().join("staging");
    let bundle = export_bundle(&image, &staging).unwrap();
    let (_, _, entries) = read_bundle(&bundle);
    assert!(entries.iter().any(|e| e.0 == "root/keep.txt"));
    assert!(!entries.iter().any(|e| e.0.contains("secret.txt")));

    fs::write(
        context.join("Dockerfile"),
        "FROM scratch\nCOPY secret.txt /secret\n",
    )
    .unwrap();
    // The ignore pattern matches `secret.txt` only at the root; sub/secret.txt
    // still matches no explicit source here, so use the ignored root file.
    fs::write(context.join("secret.txt"), b"no").unwrap();
    let mut opts = options(&context, &dir.path().join("store2"));
    opts.dockerfile = Some(Path::new("Dockerfile").into());
    let error = build(opts).await.unwrap_err().to_string();
    assert!(
        error.contains("no source files were copied") || error.contains("matched no files"),
        "{error}"
    );
}

#[tokio::test]
async fn named_chown_uses_the_stage_passwd_database() {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("project");
    let store = dir.path().join("store");
    fs::create_dir_all(&context).unwrap();
    fs::write(
        context.join("passwd"),
        "root:x:0:0:root:/root:/bin/sh\nbun:x:1000:1001:bun:/home/bun:/bin/sh\n",
    )
    .unwrap();
    fs::write(context.join("marker"), b"owned").unwrap();
    fs::write(
        context.join("Dockerfile"),
        "FROM scratch AS base\n\
         COPY passwd /etc/passwd\n\
         FROM base\n\
         COPY --chown=bun marker /owned/marker\n",
    )
    .unwrap();
    let image = build(options(&context, &store)).await.unwrap();
    let staging = dir.path().join("staging");
    let bundle = export_bundle(&image, &staging).unwrap();
    let (_, _, entries) = read_bundle(&bundle);
    let marker = entries.iter().find(|e| e.0 == "owned/marker").unwrap();
    assert_eq!((marker.2, marker.3), (1000, 1001));
    assert_eq!(marker.5.as_deref(), Some("owned"));
}

#[tokio::test]
async fn onbuild_triggers_and_healthcheck_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("project");
    let store = dir.path().join("store");
    fs::create_dir_all(&context).unwrap();
    fs::write(context.join("marker"), b"triggered-content").unwrap();
    fs::write(
        context.join("Dockerfile"),
        "FROM scratch AS base\n\
         ONBUILD COPY marker /triggered\n\
         HEALTHCHECK --interval=5s --timeout=2s --retries=3 CMD [\"true\"]\n\
         FROM base\n\
         COPY marker /regular\n",
    )
    .unwrap();
    let image = build(options(&context, &store)).await.unwrap();
    let config = &image.config["config"];
    assert_eq!(
        config["Healthcheck"]["Test"],
        serde_json::json!(["CMD", "true"])
    );
    assert_eq!(config["Healthcheck"]["Interval"], 5_000_000_000u64);
    assert_eq!(config["Healthcheck"]["Timeout"], 2_000_000_000u64);
    assert_eq!(config["Healthcheck"]["Retries"], 3);
    assert!(config.get("OnBuild").is_none());
    let staging = dir.path().join("staging");
    let bundle = export_bundle(&image, &staging).unwrap();
    let (_, _, entries) = read_bundle(&bundle);
    assert!(entries.iter().any(|e| e.0 == "triggered"));
    assert!(entries.iter().any(|e| e.0 == "regular"));
}

#[tokio::test]
async fn copy_heredocs_expand_and_write_files_without_a_shell() {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("project");
    let store = dir.path().join("store");
    fs::create_dir_all(&context).unwrap();
    fs::write(
        context.join("Dockerfile"),
        "FROM scratch\n\
         ENV WHO=world\n\
         COPY <<EOF /expanded.txt\n\
         hello ${WHO}\n\
         EOF\n\
         COPY <<'EOF' /literal.txt\n\
         hello $WHO\n\
         EOF\n",
    )
    .unwrap();
    let image = build(options(&context, &store)).await.unwrap();
    let staging = dir.path().join("staging");
    let bundle = export_bundle(&image, &staging).unwrap();
    let (_, _, entries) = read_bundle(&bundle);
    let expanded = entries.iter().find(|e| e.0 == "expanded.txt").unwrap();
    let literal = entries.iter().find(|e| e.0 == "literal.txt").unwrap();
    assert_eq!(expanded.5.as_deref(), Some("hello world\n"));
    assert_eq!(literal.5.as_deref(), Some("hello $WHO\n"));
}

#[tokio::test]
async fn add_extracts_local_tar_archives_into_the_destination_directory() {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("project");
    let store = dir.path().join("store");
    fs::create_dir_all(&context).unwrap();
    let archive_path = context.join("root.tar");
    let mut builder = tar::Builder::new(File::create(&archive_path).unwrap());
    let data = b"hello-archive\n";
    let mut header = tar::Header::new_gnu();
    header.set_path("app/hello.txt").unwrap();
    header.set_size(data.len() as u64);
    header.set_mode(0o640);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(0);
    header.set_cksum();
    builder.append(&header, &data[..]).unwrap();
    builder.finish().unwrap();
    fs::write(
        context.join("Dockerfile"),
        "FROM scratch\nADD root.tar /opt/\n",
    )
    .unwrap();
    let image = build(options(&context, &store)).await.unwrap();
    let staging = dir.path().join("staging");
    let bundle = export_bundle(&image, &staging).unwrap();
    let (_, _, entries) = read_bundle(&bundle);
    let entry = entries
        .iter()
        .find(|entry| entry.0 == "opt/app/hello.txt")
        .unwrap();
    assert_eq!(entry.1 & 0o7777, 0o640);
    assert_eq!(entry.5.as_deref(), Some("hello-archive\n"));
}

#[tokio::test]
async fn add_keeps_hardlinks_local_to_each_archive() {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("project");
    let store = dir.path().join("store");
    fs::create_dir_all(&context).unwrap();
    for (name, contents) in [("a", "apple"), ("b", "blueberry")] {
        let archive = File::create(context.join(format!("{name}.tar"))).unwrap();
        let mut tar = tar::Builder::new(archive);
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o644);
        header.set_uid(0);
        header.set_gid(0);
        header.set_size(contents.len() as u64);
        tar.append_data(&mut header, name, contents.as_bytes())
            .unwrap();
        header.set_entry_type(tar::EntryType::Link);
        header.set_size(0);
        tar.append_link(&mut header, "shared", name).unwrap();
        tar.finish().unwrap();
    }

    for (first, last) in [("a", "b"), ("b", "a")] {
        fs::write(
            context.join("Dockerfile"),
            format!("FROM scratch\nADD {first}.tar {last}.tar /out/\n"),
        )
        .unwrap();
        let image = build(options(&context, &store)).await.unwrap();
        let root = dir.path().join(format!("image-{last}"));
        image.materialize_rootfs(&root).unwrap();
        let out = root.join("out");
        let read = |name: &str| fs::read_to_string(out.join(name)).unwrap();
        assert_eq!(read("a"), "apple");
        assert_eq!(read("b"), "blueberry");
        // Only the last archive's hard link should survive the path collision.
        assert_eq!(read("shared"), read(last));
        fs::write(out.join("shared"), "updated").unwrap();
        assert_eq!(read(last), "updated");
        assert_ne!(read(first), "updated");
    }
}

#[tokio::test]
async fn copy_from_literal_stage_uses_its_contents_on_cold_and_warm_builds() {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("project");
    let store = dir.path().join("store");
    fs::create_dir_all(&context).unwrap();
    fs::write(context.join("content"), b"expected").unwrap();
    fs::write(
        context.join("Dockerfile"),
        r#"
FROM scratch AS first
COPY content /payload
COPY <<EOF /other/payload
other
EOF
FROM scratch AS unused
COPY missing /missing
FROM scratch
ARG MODE=0644
COPY --chmod=$MODE --from="FIRST" / /out/
COPY --from=0 /payload /also
COPY --from=first /payload /other/ /payload /multi/
"#,
    )
    .unwrap();
    for _ in 0..2 {
        let image = build(options(&context, &store)).await.unwrap();
        let bundle = export_bundle(&image, &dir.path().join("staging")).unwrap();
        let (_, _, entries) = read_bundle(&bundle);
        for path in ["out/payload", "also", "multi/payload"] {
            assert!(
                entries
                    .iter()
                    .any(|e| e.0 == path && e.5.as_deref() == Some("expected")),
                "{entries:?}"
            );
        }
    }
}

#[tokio::test]
async fn onbuild_plans_the_trigger_source_only_when_inherited() {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("project");
    fs::create_dir_all(&context).unwrap();
    fs::write(
        context.join("Dockerfile"),
        "FROM scratch AS data\n\
         COPY marker /input\n\
         FROM scratch AS base\n\
         ONBUILD COPY --from=data /input /out\n\
         FROM base\n",
    )
    .unwrap();
    let mut opts = options(&context, &dir.path().join("store"));
    opts.target = Some("base".into());
    // Building the parent must succeed even though the marker is missing.
    assert!(build(opts.clone()).await.unwrap().layers.is_empty());
    fs::write(context.join("marker"), b"child").unwrap();
    opts.target = None;
    let root = dir.path().join("root");
    build(opts)
        .await
        .unwrap()
        .materialize_rootfs(&root)
        .unwrap();
    assert_eq!(fs::read(root.join("out")).unwrap(), b"child");
}

#[tokio::test]
async fn copy_and_add_preserve_argument_order_across_source_kinds() {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("project");
    let store = dir.path().join("store");
    fs::create_dir_all(context.join("dir")).unwrap();
    fs::create_dir_all(context.join("dir2")).unwrap();
    fs::write(context.join("dir/name"), b"directory").unwrap();
    fs::write(context.join("dir2/name"), b"second").unwrap();
    fs::write(context.join("archived"), b"archive").unwrap();
    fs::write(context.join("name"), b"plain").unwrap();
    let mut tar = tar::Builder::new(File::create(context.join("item.tar")).unwrap());
    tar.append_path_with_name(context.join("archived"), "name")
        .unwrap();
    tar.finish().unwrap();

    for (instruction, expected) in [
        ("ADD item.tar name /data/", "plain"),
        ("ADD name item.tar /data/", "archive"),
        ("ADD dir name /data/", "plain"),
        ("ADD dir name dir /data/", "directory"),
        ("COPY dir name dir /data/", "directory"),
        ("COPY dir* dir /data/", "directory"),
        ("COPY dir dir* /data/", "second"),
        ("COPY name <<name /data/\ninline\nname", "inline\n"),
        ("COPY <<name name /data/\ninline\nname", "plain"),
        (
            "COPY <<name <<name /data/\nfirst\nname\nlast\nname",
            "last\n",
        ),
    ] {
        fs::write(
            context.join("Dockerfile"),
            format!("FROM scratch\n{instruction}\n"),
        )
        .unwrap();
        for _ in 0..2 {
            let image = build(options(&context, &store)).await.unwrap();
            let bundle = export_bundle(&image, &dir.path().join("staging")).unwrap();
            let (_, _, entries) = read_bundle(&bundle);
            let contents: Vec<_> = entries
                .iter()
                .filter(|e| e.0 == "data/name")
                .map(|e| e.5.as_deref())
                .collect();
            assert_eq!(contents, [Some(expected)], "{instruction}");
        }
    }
}

#[tokio::test]
async fn json_copy_expands_environment_and_multisource_order_wins() {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("project");
    let store = dir.path().join("store");
    fs::create_dir_all(context.join("zdir")).unwrap();
    fs::create_dir_all(context.join("adir")).unwrap();
    fs::write(context.join("zdir/config.json"), b"first").unwrap();
    fs::write(context.join("adir/config.json"), b"later").unwrap();
    fs::write(context.join("marker"), b"json-content").unwrap();
    fs::write(
        context.join("Dockerfile"),
        "FROM scratch\n\
         ENV DEST=/json\n\
         COPY zdir/ adir/ /app/\n\
         COPY [\"marker\", \"${DEST}/renamed\"]\n",
    )
    .unwrap();
    let image = build(options(&context, &store)).await.unwrap();
    let staging = dir.path().join("staging");
    let bundle = export_bundle(&image, &staging).unwrap();
    let (_, _, entries) = read_bundle(&bundle);
    let config = entries
        .iter()
        .find(|entry| entry.0 == "app/config.json")
        .unwrap();
    assert_eq!(config.5.as_deref(), Some("later"));
    let renamed = entries
        .iter()
        .find(|entry| entry.0 == "json/renamed")
        .unwrap();
    assert_eq!(renamed.5.as_deref(), Some("json-content"));
}

#[tokio::test]
async fn copy_resolves_source_and_destination_symlinks_within_roots() {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("project");
    let store = dir.path().join("store");
    fs::create_dir_all(context.join("rootfs/usr/bin")).unwrap();
    fs::write(context.join("rootfs/usr/bin/tool"), b"tool-via-symlink").unwrap();
    unix_fs::symlink("usr/bin", context.join("rootfs/bin")).unwrap();
    unix_fs::symlink("usr/bin", context.join("bin")).unwrap();
    fs::write(context.join("app"), b"dest-via-symlink").unwrap();
    fs::write(
        context.join("Dockerfile"),
        "FROM scratch AS tools\n\
         COPY rootfs/ /\n\
         FROM scratch AS final\n\
         COPY --from=tools /bin/tool /tool\n\
         COPY bin /bin\n\
         COPY app /bin/app\n\
         CMD [\"/tool\"]\n",
    )
    .unwrap();
    let image = build(options(&context, &store)).await.unwrap();
    let staging = dir.path().join("staging");
    let bundle = export_bundle(&image, &staging).unwrap();
    let (_, _, entries) = read_bundle(&bundle);
    let tool = entries.iter().find(|entry| entry.0 == "tool").unwrap();
    assert_eq!(tool.5.as_deref(), Some("tool-via-symlink"));
    let bin = entries.iter().find(|entry| entry.0 == "bin").unwrap();
    assert_eq!(bin.4, "usr/bin");
    let dest = entries
        .iter()
        .find(|entry| entry.0 == "usr/bin/app")
        .unwrap();
    assert_eq!(dest.5.as_deref(), Some("dest-via-symlink"));
}

#[tokio::test]
async fn linked_copy_is_independent_and_replaces_destination_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("project");
    let store = dir.path().join("store");
    fs::create_dir_all(context.join("rootfs/usr/bin")).unwrap();
    unix_fs::symlink("usr/bin", context.join("rootfs/bin")).unwrap();
    fs::write(context.join("app"), b"standalone").unwrap();
    let recipe = context.join("Dockerfile");
    let copy = "COPY --link --chmod=0755 app /bin/tools/";
    fs::write(&recipe, format!("FROM scratch\n{copy}\n")).unwrap();
    let standalone = build(options(&context, &store)).await.unwrap();
    for (i, workdir) in ["", "WORKDIR /existing"].iter().enumerate() {
        fs::write(
            &recipe,
            format!(
                "FROM scratch AS base\nCOPY rootfs/ /\nFROM base\n{workdir}\n{copy}\n\
             FROM scratch\nCOPY --link --from=1 /bin/tools/app /app\n"
            ),
        )
        .unwrap();
        let mut opts = options(&context, &store);
        opts.target = Some("1".into());
        let image = build(opts).await.unwrap();
        assert_eq!(
            image.layers.last().unwrap().digest,
            standalone.layers[0].digest
        );
        let root = dir.path().join(format!("root-{i}"));
        image.materialize_rootfs(&root).unwrap();
        assert!(!root.join("bin").is_symlink());
        assert_eq!(fs::read(root.join("bin/tools/app")).unwrap(), b"standalone");
        assert!(!root.join("usr/bin/tools/app").exists());
        let final_image = build(options(&context, &store)).await.unwrap();
        let out = dir.path().join(format!("out-{i}"));
        final_image.materialize_rootfs(&out).unwrap();
        assert_eq!(fs::read(out.join("app")).unwrap(), b"standalone");
    }
    fs::write(
        &recipe,
        "FROM scratch\nCOPY rootfs/ /\nCOPY --link=false app /bin/tools/\n",
    )
    .unwrap();
    let image = build(options(&context, &store)).await.unwrap();
    let root = dir.path().join("plain");
    image.materialize_rootfs(&root).unwrap();
    assert!(root.join("bin").is_symlink());
    assert_eq!(
        fs::read(root.join("usr/bin/tools/app")).unwrap(),
        b"standalone"
    );
}

#[tokio::test]
async fn copy_chown_named_group_with_numeric_uid_and_workdir_ownership() {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("project");
    let store = dir.path().join("store");
    fs::create_dir_all(&context).unwrap();
    fs::write(context.join("group"), b"app:x:1001:\n").unwrap();
    fs::write(context.join("marker"), b"owned").unwrap();
    fs::write(
        context.join("Dockerfile"),
        "FROM scratch\n\
         COPY group /etc/group\n\
         COPY --chown=1000:app marker /owned\n\
         USER 123:456\n\
         WORKDIR /new/nested\n\
         CMD [\"true\"]\n",
    )
    .unwrap();
    let image = build(options(&context, &store)).await.unwrap();
    let staging = dir.path().join("staging");
    let bundle = export_bundle(&image, &staging).unwrap();
    let (_, _, entries) = read_bundle(&bundle);
    let marker = entries.iter().find(|entry| entry.0 == "owned").unwrap();
    assert_eq!((marker.2, marker.3), (1000, 1001));
    let workdir = entries
        .iter()
        .find(|entry| entry.0 == "new/nested")
        .unwrap();
    assert_eq!((workdir.2, workdir.3), (123, 456));
    let parent = entries.iter().find(|entry| entry.0 == "new").unwrap();
    assert_eq!((parent.2, parent.3), (123, 456));
}

#[tokio::test]
async fn quoted_double_heredoc_copy_stays_literal() {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("project");
    let store = dir.path().join("store");
    fs::create_dir_all(&context).unwrap();
    fs::write(
        context.join("Dockerfile"),
        "FROM scratch\n\
         ENV TEMPLATE=expanded\n\
         COPY <<\"EOF\" /literal\n\
         ${TEMPLATE}\n\
         EOF\n",
    )
    .unwrap();
    let image = build(options(&context, &store)).await.unwrap();
    let staging = dir.path().join("staging");
    let bundle = export_bundle(&image, &staging).unwrap();
    let (_, _, entries) = read_bundle(&bundle);
    let literal = entries.iter().find(|entry| entry.0 == "literal").unwrap();
    assert_eq!(literal.5.as_deref(), Some("${TEMPLATE}\n"));
}

#[tokio::test]
async fn from_named_service_context_preserves_base_image_config() {
    let dir = tempfile::tempdir().unwrap();
    let base_context = dir.path().join("base");
    let web_context = dir.path().join("web");
    let store = dir.path().join("store");
    fs::create_dir_all(&base_context).unwrap();
    fs::create_dir_all(&web_context).unwrap();
    fs::write(base_context.join("base-marker"), b"base").unwrap();
    fs::write(
        base_context.join("Dockerfile"),
        "FROM scratch\n\
         ENV BASE=yes\n\
         COPY base-marker /base-marker\n\
         CMD [\"/base-marker\"]\n",
    )
    .unwrap();
    let base = build(options(&base_context, &store)).await.unwrap();
    fs::write(web_context.join("web-marker"), b"web").unwrap();
    fs::write(
        web_context.join("Dockerfile"),
        "FROM base\nCOPY web-marker /web-marker\n",
    )
    .unwrap();
    let mut opts = options(&web_context, &store);
    opts.named_contexts
        .insert("base".into(), base_context.clone());
    opts.named_context_bases.insert(
        "base".into(),
        roka_builder::NamedBaseImage {
            config: base.config.clone(),
            layers: base.layers.clone(),
        },
    );
    let image = build(opts).await.unwrap();
    assert_eq!(
        image.config["config"]["Cmd"],
        serde_json::json!(["/base-marker"])
    );
    let env = image.config["config"]["Env"].as_array().unwrap();
    assert!(env.iter().any(|value| value == "BASE=yes"));
    assert_eq!(image.layers.len(), base.layers.len() + 1);
    let staging = dir.path().join("staging");
    let bundle = export_bundle(&image, &staging).unwrap();
    let (_, _, entries) = read_bundle(&bundle);
    assert!(entries.iter().any(|entry| entry.0 == "base-marker"));
    assert!(entries.iter().any(|entry| entry.0 == "web-marker"));
}

#[tokio::test]
async fn frontend_labels_override_dockerfile_labels() {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("project");
    let store = dir.path().join("store");
    fs::create_dir_all(&context).unwrap();
    fs::write(
        context.join("Dockerfile"),
        "FROM scratch\nLABEL source=dockerfile only=docker\n",
    )
    .unwrap();
    let mut opts = options(&context, &store);
    opts.labels.insert("source".into(), "frontend".into());
    opts.labels.insert("extra".into(), "compose".into());
    let image = build(opts).await.unwrap();
    let labels = &image.config["config"]["Labels"];
    assert_eq!(labels["source"], "frontend");
    assert_eq!(labels["only"], "docker");
    assert_eq!(labels["extra"], "compose");
}

#[tokio::test]
async fn copy_later_file_replaces_earlier_directory_subtree() {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("project");
    let store = dir.path().join("store");
    fs::create_dir_all(context.join("zdir/config")).unwrap();
    fs::create_dir_all(context.join("adir")).unwrap();
    fs::write(context.join("zdir/config/child"), b"old").unwrap();
    fs::write(context.join("adir/config"), b"later").unwrap();
    fs::write(
        context.join("Dockerfile"),
        "FROM scratch\nCOPY zdir/ adir/ /app/\n",
    )
    .unwrap();
    let image = build(options(&context, &store)).await.unwrap();
    let staging = dir.path().join("staging");
    let bundle = export_bundle(&image, &staging).unwrap();
    let (_, _, entries) = read_bundle(&bundle);
    let config = entries
        .iter()
        .find(|entry| entry.0 == "app/config")
        .expect("later file should win");
    assert_eq!(config.5.as_deref(), Some("later"));
    assert!(
        !entries
            .iter()
            .any(|entry| entry.0.starts_with("app/config/"))
    );
}

#[tokio::test]
async fn workdir_follows_existing_directory_symlinks_with_ownership() {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("project");
    let store = dir.path().join("store");
    fs::create_dir_all(context.join("fs/usr/bin")).unwrap();
    unix_fs::symlink("usr/bin", context.join("fs/bin")).unwrap();
    fs::write(
        context.join("Dockerfile"),
        "FROM scratch\n\
         COPY fs/ /\n\
         USER 123:456\n\
         WORKDIR /bin/work\n\
         CMD [\"true\"]\n",
    )
    .unwrap();
    let image = build(options(&context, &store)).await.unwrap();
    assert_eq!(image.config["config"]["WorkingDir"], "/bin/work");
    let staging = dir.path().join("staging");
    let bundle = export_bundle(&image, &staging).unwrap();
    let (_, _, entries) = read_bundle(&bundle);
    let work = entries
        .iter()
        .find(|entry| entry.0 == "usr/bin/work")
        .expect("resolved working directory should be created");
    assert_eq!((work.2, work.3), (123, 456));
    assert!(!entries.iter().any(|entry| entry.0 == "bin/work"));
}

#[tokio::test]
async fn copy_from_follows_final_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("project");
    let store = dir.path().join("store");
    fs::create_dir_all(context.join("fs/realdir")).unwrap();
    fs::write(context.join("fs/realdir/file"), b"hi").unwrap();
    unix_fs::symlink("realdir", context.join("fs/linkdir")).unwrap();
    unix_fs::symlink("realdir/file", context.join("fs/linkfile")).unwrap();
    fs::write(
        context.join("Dockerfile"),
        "FROM scratch AS tools\n\
         COPY fs/ /\n\
         FROM scratch AS final\n\
         COPY --from=tools /linkfile /out/\n\
         COPY --from=tools /linkdir /dir/\n\
         CMD [\"x\"]\n",
    )
    .unwrap();
    let image = build(options(&context, &store)).await.unwrap();
    let staging = dir.path().join("staging");
    let bundle = export_bundle(&image, &staging).unwrap();
    let (_, _, entries) = read_bundle(&bundle);
    let copied_file = entries
        .iter()
        .find(|entry| entry.0 == "out/linkfile")
        .expect("symlinked file should be copied under its logical name");
    assert_eq!(copied_file.4, "");
    assert_eq!(copied_file.5.as_deref(), Some("hi"));
    let copied_dir_file = entries
        .iter()
        .find(|entry| entry.0 == "dir/file")
        .expect("symlinked directory contents should be copied");
    assert_eq!(copied_dir_file.5.as_deref(), Some("hi"));
    assert!(!entries.iter().any(|entry| entry.0 == "out/realdir"));
}

#[tokio::test]
async fn named_context_dockerignore_filters_resolved_symlink_logical_path() {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("project");
    let extra = dir.path().join("extra");
    let store = dir.path().join("store");
    fs::create_dir_all(context.join("project")).unwrap();
    fs::create_dir_all(extra.join("realdir")).unwrap();
    fs::write(context.join("marker"), b"ok").unwrap();
    fs::write(extra.join("realdir/file"), b"secret").unwrap();
    unix_fs::symlink("realdir/file", extra.join("linkfile")).unwrap();
    fs::write(extra.join(".dockerignore"), b"linkfile\n").unwrap();
    fs::write(
        context.join("Dockerfile"),
        "FROM scratch\nCOPY --from=extra /linkfile /out/\n",
    )
    .unwrap();
    let mut opts = options(&context, &store);
    opts.named_contexts.insert("extra".into(), extra);
    let error = build(opts).await.unwrap_err().to_string();
    assert!(
        error.contains("no source files were copied") || error.contains("matched no files"),
        "{error}"
    );
}

#[tokio::test]
async fn copy_reincludes_children_by_logical_name_below_a_directory_alias() {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("project");
    let extra = dir.path().join("extra");
    fs::create_dir(&context).unwrap();
    fs::create_dir_all(extra.join("real/sub")).unwrap();
    unix_fs::symlink("real", extra.join("alias")).unwrap();
    fs::write(extra.join("real/sub/keep"), b"wanted").unwrap();
    fs::write(extra.join("real/sub/omit"), b"skipped").unwrap();
    fs::write(extra.join(".dockerignore"), "alias/sub\n!alias/sub/keep\n").unwrap();
    fs::write(
        context.join("Dockerfile"),
        "FROM scratch\nCOPY --from=extra /alias /out/\n",
    )
    .unwrap();
    let mut opts = options(&context, &dir.path().join("store"));
    opts.named_contexts.insert("extra".into(), extra);
    let image = build(opts).await.unwrap();
    let (_, _, entries) = read_bundle(&export_bundle(&image, &dir.path().join("bundle")).unwrap());
    assert!(entries.iter().any(|e| e.0 == "out/sub/keep"));
    assert!(!entries.iter().any(|e| e.0 == "out/sub/omit"));
}

#[tokio::test]
async fn repeated_multistage_build_skips_extraction_and_rechecks_context_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("store");
    let context = dir.path().join("src");
    fs::create_dir(&context).unwrap();
    let recipe = context.join("Dockerfile");
    fs::write(&recipe, "FROM scratch\nCOPY original /original\n").unwrap();
    fs::write(context.join("original"), "base").unwrap();
    let base = build(options(&context, &store)).await.unwrap();
    let mut opts = options(&context, &store);
    opts.named_contexts.insert("base".into(), context.clone());
    opts.named_context_bases.insert(
        "base".into(),
        roka_builder::NamedBaseImage {
            config: base.config.clone(),
            layers: base.layers.clone(),
        },
    );
    let dockerfile = "FROM base AS tools\n\
                      COPY tool /tool\n\
                      FROM tools AS build\n\
                      WORKDIR /app\n\
                      COPY value ./\n\
                      FROM tools\n\
                      WORKDIR /result\n\
                      COPY --from=build --chmod=644 /app/value ./\n";
    fs::write(&recipe, dockerfile).unwrap();
    fs::write(context.join("tool"), "tool").unwrap();
    fs::write(context.join("value"), "one").unwrap();
    let first = build(opts.clone()).await.unwrap();
    let mut trees = fs::read_dir(store.join("lower"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_dir());
    let lower = trees.next().unwrap();
    assert!(trees.next().is_none());
    assert!(lower.join("original").exists());
    assert!(!lower.join("tool").exists());
    assert!(!lower.join("app").exists());
    let marker = File::open(lower.with_extension("used")).unwrap();
    marker
        .set_modified(std::time::SystemTime::UNIX_EPOCH)
        .unwrap();
    let repeat = build(opts.clone()).await.unwrap();
    assert_eq!(first.config_id, repeat.config_id);
    assert_eq!(first.layers, repeat.layers);
    // No writable stage requested a base on this build.
    assert_eq!(
        marker.metadata().unwrap().modified().unwrap(),
        std::time::SystemTime::UNIX_EPOCH
    );

    fs::write(context.join("value"), "two").unwrap();
    let changed = build(opts.clone()).await.unwrap();
    assert_ne!(changed.config_id, first.config_id);
    let output = dir.path().join("out");
    changed.materialize_rootfs(&output).unwrap();
    assert_eq!(
        fs::read_to_string(output.join("result/value")).unwrap(),
        "two"
    );
    assert!(!lower.join("result").exists());

    fs::write(&recipe, dockerfile.replace("--chmod=644", "--chmod=755")).unwrap();
    let executable = build(opts.clone()).await.unwrap();
    assert_ne!(changed.config_id, executable.config_id);
    opts.no_cache = true;
    assert_eq!(
        build(opts.clone()).await.unwrap().config_id,
        executable.config_id
    );
    opts.no_cache = false;
    fs::write(context.join(".dockerignore"), "value\n").unwrap();
    assert!(build(opts).await.is_err());
}

#[tokio::test]
async fn copy_only_rebuilds_release_unreferenced_layers_during_another_export() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("store");
    let context = dir.path().join("context");
    fs::create_dir(&context).unwrap();
    fs::write(context.join("Dockerfile"), "FROM scratch\nCOPY app /app\n").unwrap();
    fs::write(context.join("app"), "first").unwrap();
    let first = build(options(&context, &store)).await.unwrap();
    let path = first.blob_path(&first.layers[0].digest);
    for n in 0..12 {
        fs::write(context.join("app"), format!("worktree change {n}")).unwrap();
        let second = build(options(&context, &store)).await.unwrap();
        assert_ne!(first.config_id, second.config_id);
        let finished = second.blob_path(&second.layers[0].digest);
        drop(second);
        assert!(!finished.exists());
        assert!(path.exists());
    }
    export_bundle(&first, &dir.path().join("export")).unwrap();
    assert!(path.exists());
    drop(first);
    assert_eq!(fs::read_dir(store.join("blobs/sha256")).unwrap().count(), 0);
}

#[tokio::test]
async fn large_local_copies_reuse_verified_bytes_and_repair_corruption() {
    use std::os::unix::fs::MetadataExt;
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("src");
    fs::create_dir(&context).unwrap();
    let store = dir.path().join("cache");
    fs::write(
        context.join("Dockerfile"),
        "FROM scratch\nCOPY input /data\n",
    )
    .unwrap();
    fs::write(context.join("input"), vec![42; 256 * 1024]).unwrap();
    let opts = options(&context, &store);
    let first = build(opts.clone()).await.unwrap();
    let path = first.blob_path(&first.layers[0].digest);
    let original = File::open(&path).unwrap();
    let bytes = fs::read(&path).unwrap();
    let repeated = build(opts.clone()).await.unwrap();
    assert_eq!(first.config_id, repeated.config_id);
    assert_eq!(
        original.metadata().unwrap().ino(),
        fs::metadata(&path).unwrap().ino()
    );
    fs::write(&path, vec![0; bytes.len()]).unwrap();
    let repaired = build(opts.clone()).await.unwrap();
    assert_eq!(first.config_id, repaired.config_id);
    assert_eq!(fs::read(&path).unwrap(), bytes);
    // A same-size edit with the original timestamp must miss the cache.
    let input = context.join("input");
    let modified = fs::metadata(&input).unwrap().modified().unwrap();
    fs::write(&input, vec![41; 256 * 1024]).unwrap();
    File::open(&input).unwrap().set_modified(modified).unwrap();
    let edited = build(opts.clone()).await.unwrap();
    assert_ne!(first.config_id, edited.config_id);
    let mut uncached = opts;
    uncached.no_cache = true;
    let fresh = build(uncached).await.unwrap();
    assert_eq!(edited.config_id, fresh.config_id);
    assert_eq!(edited.layers, fresh.layers);
}

#[tokio::test]
async fn oversized_copy_verifies_streamed_content_after_reuse() {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("src");
    fs::create_dir(&context).unwrap();
    let store = dir.path().join("cache");
    fs::write(
        context.join("Dockerfile"),
        "FROM scratch\nCOPY input /data\n",
    )
    .unwrap();
    let mut input = vec![33; 9 * 1024 * 1024];
    *input.last_mut().unwrap() = 42;
    fs::write(context.join("input"), &input).unwrap();
    let opts = options(&context, &store);
    let first = build(opts.clone()).await.unwrap();
    let repeated = build(opts).await.unwrap();
    assert_eq!(first.config_id, repeated.config_id);
    let blob = File::open(first.blob_path(&first.layers[0].digest)).unwrap();
    let mut layer = tar::Archive::new(zstd::Decoder::new(blob).unwrap());
    let mut entries = layer.entries().unwrap();
    let mut file = entries.next().unwrap().unwrap();
    let mut result = Vec::new();
    file.read_to_end(&mut result).unwrap();
    assert_eq!(result.len(), input.len());
    assert!(result == input);
}
