use super::super::{Mapping, Record, admission, sha};
use super::*;
use oci_spec::image::MediaType;
use serde_json::json;
use std::{io::Write, os::unix::fs::symlink};

fn layer(name: &str, bytes: &[u8], kind: tar::EntryType) -> Result<Vec<u8>> {
    let mut archive = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_ustar();
    header.set_size(bytes.len() as u64);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(0);
    header.set_mode(0o755);
    header.set_entry_type(kind);
    if kind.is_symlink() {
        header.set_link_name("other")?;
    }
    archive.append_data(&mut header, name, bytes)?;
    archive.into_inner()
}

fn add(tail: &mut Tail, name: &str, data: &[u8], kind: tar::EntryType) -> Result<bool> {
    let mut file = tempfile::tempfile()?;
    file.write_all(&layer(name, data, kind)?)?;
    tail.add(&mut file)
}

#[test]
fn only_replace_regular_payloads_with_identical_layout() -> Result<()> {
    use tar::EntryType::{Directory, Regular, Symlink};
    let mut a = Tail::default();
    let mut b = Tail::default();
    assert!(add(&mut a, "app/file", b"abc", Regular)?);
    assert!(add(&mut b, "app/file", b"changed size", Regular)?);
    assert!(a.shape().is_some());
    assert_eq!(a.shape(), b.shape());
    assert!(add(&mut a, "app/new", b"", Regular)?);
    assert_ne!(a.shape(), b.shape());
    assert!(!add(&mut b, "app/file", b"", Regular)?);
    for (path, kind) in [
        ("link", Symlink),
        ("link", tar::EntryType::new(b'1')),
        (".wh.hidden", Regular),
        ("app/.wh..wh..opq", Regular),
    ] {
        assert!(!add(&mut Tail::default(), path, b"", kind)?);
    }
    let mut collision = Tail::default();
    assert!(add(&mut collision, "a/b", b"", Directory)?);
    assert!(add(&mut collision, "a", b"abc", Regular)?);
    assert!(collision.shape().is_none());
    Ok(())
}

#[test]
fn checks_replacements_and_detects_damage_with_restored_mtime() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let base = root.join("base");
    let edit = root.join("edit");
    fs::write(&base, "one")?;
    fs::hard_link(&base, root.join("second"))?;
    symlink("base", root.join("link"))?;
    fs::write(&edit, "new")?;
    let mut tail = Tail::default();
    assert!(add(&mut tail, "edit", b"new", tar::EntryType::Regular)?);
    let (allocated, first) = fingerprint(root, &tail)?;
    assert_eq!(allocated, collect::allocated(root)?);
    let stamp = base.metadata()?.modified()?;
    fs::write(&base, "two")?;
    File::open(&base)?.set_modified(stamp)?;
    assert_ne!(fingerprint(root, &tail)?.1, first);
    fs::write(&edit, "old")?;
    assert!(fingerprint(root, &tail).is_err());
    fs::remove_file(&edit)?;
    assert!(fingerprint(root, &tail).is_err());
    symlink("base", &edit)?;
    assert!(fingerprint(root, &tail).is_err());
    Ok(())
}

#[test]
fn retained_prefix_still_authenticates_transport_and_enforces_prior_links() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let store = Store::at(
        root.join("store"),
        Mapping {
            uid: "0 1000 1".into(),
            gid: "0 1000 1".into(),
        },
    )?;
    let objects = root.join("blobs/sha256");
    fs::create_dir_all(&objects)?;
    let put = |raw: &[u8]| -> Result<Descriptor> {
        let digest = sha(raw);
        fs::write(objects.join(&digest), raw)?;
        Ok(Descriptor::new(
            MediaType::ImageLayer,
            raw.len() as u64,
            format!("sha256:{digest}")
                .parse::<oci_spec::image::Digest>()
                .unwrap(),
        ))
    };
    let mut base = layer("link", b"", tar::EntryType::Symlink)?;
    base.resize(4 * 1024 * 1024, 0);
    let lower = put(&base)?;
    let top = put(&layer("app", b"changed", tar::EntryType::Regular)?)?;
    let plan = |upper: &Descriptor| -> Result<String> {
        let config = admission::write_json(
            &objects,
            &json!({
                "architecture": if cfg!(target_arch="x86_64") {"amd64"} else {"arm64"},
                "os":"linux","rootfs":{"type":"layers","diff_ids":[lower.digest(),upper.digest()]}
            }),
            MediaType::ImageConfig,
        )?;
        Ok(admission::write_json(
            &objects,
            &json!({
                "schemaVersion":2, "config":config,"layers":[lower,upper]
            }),
            MediaType::ImageManifest,
        )?
        .digest()
        .to_string())
    };
    let pin = plan(&top)?;
    let mut original = Import::refresh(&store);
    let (config, _) =
        admission::prepare(root, &root.join("initial"), &pin, &store.map, &mut original)?;
    let id = sha(&config);
    let path = store.objects.join(&id);
    fs::create_dir_all(path.join("rootfs"))?;
    fs::write(path.join("config.json"), config)?;
    fs::write(
        path.join("record.json"),
        serde_json::to_vec(&Record {
            version: 1,
            source_digest: pin.clone(),
            allocated_bytes: 0,
            mapping: Mapping {
                uid: store.map.uid.clone(),
                gid: store.map.gid.clone(),
            },
        })?,
    )?;
    let previous = Arc::new(Checkpoint {
        id,
        manifest: pin.clone(),
        prefix: original.prefix,
        remaining: original.saved.take().unwrap(),
        shape: original.tail.shape().unwrap(),
        tree: [0; 32],
    });
    let candidate = || Import {
        previous: Some(previous.clone()),
        ..Import::refresh(&store)
    };
    let mut hot = candidate();
    let image = root.join("hot");
    let (_, transport) = admission::prepare(root, &image, &pin, &store.map, &mut hot)?;
    assert!(hot.reused());
    assert!(
        !image
            .join("blobs/sha256")
            .join(lower.digest().digest())
            .exists()
    );
    assert_eq!(
        fs::read(transport.path().join(lower.digest().digest()))?,
        base
    );
    let invalid = put(&layer("link/file", b"invalid", tar::EntryType::Regular)?)?;
    let err = admission::prepare(
        root,
        &root.join("invalid"),
        &plan(&invalid)?,
        &store.map,
        &mut candidate(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("through symlink"));
    let layers = [lower.clone(), top.clone()];
    let mut diffs = [lower.digest().to_string(), top.digest().to_string()];
    let state = candidate().plan(&layers, &diffs).unwrap();
    assert!(state.links.contains(Path::new("link")));
    assert_eq!(state.entries, 199999);
    assert_eq!(state.expanded, 2 * 1024 * 1024 * 1024 - base.len() as u64);
    diffs.swap(0, 1);
    assert!(candidate().plan(&layers, &diffs).is_none());
    diffs.swap(0, 1);
    base[0] ^= 1;
    fs::write(objects.join(lower.digest().digest()), base)?;
    let err = admission::prepare(
        root,
        &root.join("damaged"),
        &pin,
        &store.map,
        &mut candidate(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("digest mismatch"));
    drop(hot);
    fs::remove_dir_all(path)?;
    assert!(candidate().plan(&layers, &diffs).is_none());
    Ok(())
}

#[test]
fn independent_output_keeps_directory_metadata_and_links() -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let tmp = tempfile::tempdir()?;
    let store = Store::at(
        tmp.path().join("store"),
        Mapping {
            uid: "0 1000 1".into(),
            gid: "0 1000 1".into(),
        },
    )?;
    let stage = store.stage()?;
    let prefix = stage.path().join("prepared/rootfs");
    let parent = prefix.join("app");
    fs::create_dir_all(&parent)?;
    fs::write(prefix.join("base"), b"old")?;
    let stamp = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(42);
    File::open(&parent)?.set_modified(stamp)?;
    symlink("app", prefix.join("alias"))?;
    assert!(child_directory(&prefix, Path::new("alias")).is_err());
    assert!(child_directory(&prefix, Path::new("../")).is_err());
    let suffix = tmp.path().join("suffix");
    fs::create_dir_all(suffix.join("app/lib"))?;
    fs::write(suffix.join("app/lib/data"), b"new")?;
    fs::hard_link(suffix.join("app/lib/data"), suffix.join("app/other"))?;
    let ready = Ready {
        stage,
        count: 1,
        prefix: [0; 32],
        remaining: Bounds {
            expanded: 0,
            entries: 0,
            links: BTreeSet::new(),
        },
        cwd: "app".into(),
        invalid: false,
    };
    let mut import = Import {
        early: Some(ready),
        ..Import::default()
    };
    import.verify_child(Path::new("app/lib/file"));
    assert!(!import.early.as_ref().unwrap().invalid);
    for unsafe_path in [
        "app",
        "app2/second",
        "app/.wh.hidden",
        "app/dir/.wh..wh..opq",
        "other",
    ] {
        import.verify_child(Path::new(unsafe_path));
        let ready = import.early.as_mut().unwrap();
        assert!(ready.invalid);
        assert!(ready.install(&suffix).is_err());
        ready.invalid = false;
    }
    import.early.unwrap().install(&suffix)?;
    assert_eq!(fs::read(suffix.join("base"))?, b"old");
    assert_eq!(suffix.join("app").metadata()?.modified()?, stamp);
    assert_eq!(fs::read(suffix.join("app/other"))?, b"new");
    assert_eq!(
        suffix.join("app/other").metadata()?.ino(),
        suffix.join("app/lib/data").metadata()?.ino()
    );
    Ok(())
}
