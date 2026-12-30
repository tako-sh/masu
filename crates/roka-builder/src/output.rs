use std::fs::{self, File};
use std::io::{self, BufReader, Cursor, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde_json::json;

use crate::builder::BuiltImage;
use crate::store::{
    MEDIA_DOCKER_TAR, MEDIA_DOCKER_TAR_GZIP, MEDIA_TAR, MEDIA_TAR_GZIP, MEDIA_TAR_ZSTD, sha256_hex,
};
use crate::tarwrite::HashingWriter;
use crate::{BuildError, Result};

const OCI_MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
const OCI_CONFIG: &str = "application/vnd.oci.image.config.v1+json";

fn oci_layer_media_type(layer: &crate::store::Layer) -> &'static str {
    match layer.media_type.as_str() {
        MEDIA_TAR | MEDIA_DOCKER_TAR => MEDIA_TAR,
        MEDIA_TAR_GZIP | MEDIA_DOCKER_TAR_GZIP => MEDIA_TAR_GZIP,
        MEDIA_TAR_ZSTD => MEDIA_TAR_ZSTD,
        other if other.contains("zstd") => MEDIA_TAR_ZSTD,
        other if other.contains("gzip") => MEDIA_TAR_GZIP,
        _ => MEDIA_TAR,
    }
}

// Local layouts and registry uploads must address the same bytes.
pub(crate) fn oci_manifest(image: &BuiltImage) -> Result<(String, Vec<u8>)> {
    let layers: Vec<_> = image
        .layers
        .iter()
        .map(|layer| {
            json!({
                "mediaType": oci_layer_media_type(layer),
                "digest": layer.digest,
                "size": layer.size,
            })
        })
        .collect();
    let manifest = json!({
        "schemaVersion": 2,
        "mediaType": OCI_MANIFEST,
        "config": {
            "mediaType": OCI_CONFIG,
            "digest": image.config_id,
            "size": image.config_bytes.len(),
        },
        "layers": layers,
    });
    let manifest_bytes =
        serde_json::to_vec(&manifest).map_err(|e| BuildError::new(e.to_string()))?;
    let manifest_hex = sha256_hex(&manifest_bytes);
    Ok((manifest_hex, manifest_bytes))
}

pub fn export_oci_layout(image: &BuiltImage, destination: &Path, tag: &str) -> Result<()> {
    write_layout(image, destination, tag, false).map(|_| ())
}

impl BuiltImage {
    /// Private, short-lived layout for the local runtime. The returned
    /// directory must remain alive and read-only through import. Public
    /// exports always copy their layers, so edits cannot affect the cache.
    pub fn runtime_layout(&self) -> Result<(tempfile::TempDir, String)> {
        let dir = self.store.workdir()?;
        let digest = write_layout(self, dir.path(), "roka:local", true)?;
        Ok((dir, digest))
    }
}

// Readers may still be using the previous index while a new export is being
// prepared. Never truncate a published file, even when repairing a bad blob.
fn publish(path: &Path, write: impl FnOnce(&mut File) -> Result<()>) -> Result<()> {
    let mut temp = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o666))
        .tempfile_in(path.parent().ok_or("missing OCI layout directory")?)?;
    write(temp.as_file_mut())?;
    temp.as_file().sync_data()?;
    temp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

// A repeated export can reuse the config, manifest, layout marker and index.
// Compare the actual bytes on a single descriptor. Keep the read bounded even
// if a concurrent writer grows the file, and never follow a link or wait on a FIFO.
fn same_metadata(path: &Path, expected: &[u8]) -> bool {
    let Ok(mut file) = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
    else {
        return false;
    };
    if !file.metadata().is_ok_and(|meta| {
        meta.is_file() && meta.nlink() == 1 && meta.len() == expected.len() as u64
    }) {
        return false;
    }
    let mut buffer = [0; 8192];
    for chunk in expected.chunks(buffer.len()) {
        let bytes = &mut buffer[..chunk.len()];
        if file.read_exact(bytes).is_err() || bytes != chunk {
            return false;
        }
    }
    matches!(file.read(&mut buffer[..1]), Ok(0))
}

fn write_layout(image: &BuiltImage, destination: &Path, tag: &str, link: bool) -> Result<String> {
    let blobs = destination.join("blobs/sha256");
    fs::create_dir_all(&blobs)?;
    let write = |path: PathBuf, data: &[u8]| -> Result<()> {
        if link {
            // The runtime layout is private until the entire export succeeds.
            fs::write(path, data)?;
            Ok(())
        } else if same_metadata(&path, data) {
            Ok(())
        } else {
            publish(&path, |out| Ok(out.write_all(data)?))
        }
    };
    let config_hex = image.config_hex()?;
    if sha256_hex(&image.config_bytes) != config_hex {
        return Err(BuildError::new("image config failed digest verification"));
    }
    write(blobs.join(config_hex), &image.config_bytes)?;
    for layer in &image.layers {
        let hex = layer.digest_hex()?;
        let path = image.store.blob_path(&layer.digest);
        let meta = fs::metadata(&path)
            .map_err(|e| BuildError::new(format!("read layer {}: {e}", layer.digest)))?;
        if !meta.is_file() || meta.len() != layer.size {
            return Err(BuildError::new(format!(
                "layer blob {} is missing or has the wrong size",
                layer.digest
            )));
        }
        let target = blobs.join(hex);
        let ready = if link {
            fs::hard_link(&path, &target).is_ok()
        } else {
            target.symlink_metadata().is_ok_and(|m| m.nlink() == 1) && layer.matches_file(&target)
        };
        if !ready {
            publish(&target, |out| {
                let mut input = BufReader::with_capacity(128 * 1024, File::open(&path)?);
                let mut writer = HashingWriter::new(out);
                io::copy(&mut input, &mut writer)?;
                let (_, digest, size) = writer.finish();
                if size != layer.size || hex::encode(digest) != hex {
                    return Err(BuildError::new(format!(
                        "exported layer {} failed digest verification",
                        layer.digest
                    )));
                }
                Ok(())
            })?;
        }
    }
    let (manifest_hex, manifest_bytes) = oci_manifest(image)?;
    write(blobs.join(&manifest_hex), &manifest_bytes)?;
    write(
        destination.join("oci-layout"),
        br#"{"imageLayoutVersion":"1.0.0"}"#,
    )?;
    let index = json!({
        "schemaVersion": 2,
        "manifests": [{
            "mediaType": OCI_MANIFEST,
            "digest": format!("sha256:{manifest_hex}"),
            "size": manifest_bytes.len(),
            "annotations": {
                "org.opencontainers.image.ref.name": tag,
                "io.containerd.image.name": tag,
            },
        }],
    });
    // The index is the commit point for the whole layout.
    write(
        destination.join("index.json"),
        &serde_json::to_vec(&index).map_err(|e| BuildError::new(e.to_string()))?,
    )?;
    Ok(format!("sha256:{manifest_hex}"))
}

pub fn export_docker_archive(
    image: &BuiltImage,
    destination: &Path,
    repo_tags: &[String],
) -> Result<()> {
    write_bundle_tar(image, destination, repo_tags)
}

pub fn export_bundle(image: &BuiltImage, staging_root: &Path) -> Result<PathBuf> {
    let images = staging_root.join("images");
    fs::create_dir_all(&images)?;
    let hex = image.config_hex()?.to_string();
    let destination = images.join(format!("{hex}.tar"));
    write_bundle_tar(image, &destination, &[])?;
    Ok(destination)
}

fn write_bundle_tar(image: &BuiltImage, destination: &Path, repo_tags: &[String]) -> Result<()> {
    let parent = destination.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let temp = tempfile::NamedTempFile::new_in(parent)?;
    let writer = temp.as_file().try_clone()?;
    let mut builder = tar::Builder::new(writer);
    let layers: Vec<String> = (0..image.layers.len())
        .map(|index| format!("layers/{index}.tar"))
        .collect();
    let manifest_bytes = serde_json::to_vec(&json!([{
        "Config": "config.json",
        "RepoTags": repo_tags,
        "Layers": layers,
    }]))
    .map_err(|e| BuildError::new(e.to_string()))?;
    append_bytes(&mut builder, "manifest.json", &manifest_bytes)?;
    append_bytes(&mut builder, "config.json", &image.config_bytes)?;
    for (index, layer) in image.layers.iter().enumerate() {
        let path = image.store.blob_path(&layer.digest);
        let mut file = File::open(&path)
            .map_err(|e| BuildError::new(format!("open layer {}: {e}", layer.digest)))?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.len() != layer.size {
            return Err(BuildError::new(format!(
                "layer blob {} is missing or has the wrong size",
                layer.digest
            )));
        }
        let name = format!("layers/{index}.tar");
        append_reader(&mut builder, &name, layer.size, &mut file)?;
    }
    builder.finish()?;
    let file = builder.into_inner()?;
    file.sync_data()?;
    drop(file);
    temp.persist(destination).map_err(|e| {
        BuildError::new(format!(
            "write image archive {}: {}",
            destination.display(),
            e.error
        ))
    })?;
    Ok(())
}

fn append_bytes<W: std::io::Write>(
    builder: &mut tar::Builder<W>,
    name: &str,
    data: &[u8],
) -> Result<()> {
    let mut reader = Cursor::new(data);
    append_reader(builder, name, data.len() as u64, &mut reader)
}

fn append_reader<W: std::io::Write>(
    builder: &mut tar::Builder<W>,
    name: &str,
    size: u64,
    reader: &mut impl Read,
) -> Result<()> {
    let mut header = tar::Header::new_ustar();
    header.set_entry_type(tar::EntryType::Regular);
    header.set_mode(0o644);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(0);
    header.set_size(size);
    builder
        .append_data(&mut header, name, reader)
        .map_err(|e| BuildError::new(format!("write archive member {name}: {e}")))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;
    use serde_json::Value;

    fn fake_image(dir: &tempfile::TempDir) -> BuiltImage {
        let store = Store::new(dir.path().join("store"))
            .unwrap()
            .begin_build()
            .unwrap();
        let raw = dir.path().join("layer.tar");
        fs::write(&raw, b"0123456789".repeat(100)).unwrap();
        let diff_id = format!("sha256:{}", sha256_hex(&fs::read(&raw).unwrap()));
        let layer = store.store_layer_from_tar(&raw, &diff_id).unwrap();
        let config = json!({
            "architecture": "arm64",
            "os": "linux",
            "config": {"Cmd": ["/bin/sh"]},
            "rootfs": {"type": "layers", "diff_ids": [diff_id]},
        });
        let config_bytes = serde_json::to_vec(&config).unwrap();
        BuiltImage {
            store,
            config_id: format!("sha256:{}", sha256_hex(&config_bytes)),
            config,
            config_bytes,
            layers: vec![layer],
            platform: crate::Platform::parse("linux/arm64").unwrap(),
        }
    }

    #[test]
    fn runtime_layout_survives_peer_cleanup_until_import_finishes() {
        let dir = tempfile::tempdir().unwrap();
        let image = fake_image(&dir);
        let (layout, manifest) = image.runtime_layout().unwrap();
        let peer = Store::new(image.store.root().to_owned()).unwrap();
        drop(peer.begin_build().unwrap());
        let blob = layout.path().join("blobs/sha256").join(&manifest[7..]);
        assert_eq!(sha256_hex(&fs::read(blob).unwrap()), manifest[7..]);

        // Leave the directory behind as an interrupted importer would.
        let abandoned = layout.keep();
        drop(image);
        assert!(!abandoned.exists());
    }

    #[test]
    fn only_private_runtime_layouts_share_layer_storage() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let image = fake_image(&dir);
        let (layout, manifest) = image.runtime_layout().unwrap();
        let layer = &image.layers[0];
        let source = image.blob_path(&layer.digest);
        let path = Path::new("blobs/sha256").join(layer.digest_hex().unwrap());
        let inode = fs::metadata(&source).unwrap().ino();
        assert_eq!(
            inode,
            fs::metadata(layout.path().join(&path)).unwrap().ino()
        );
        let manifest_bytes =
            fs::read(layout.path().join("blobs/sha256").join(&manifest[7..])).unwrap();
        assert_eq!(sha256_hex(&manifest_bytes), manifest[7..]);
        drop(layout);
        let export = dir.path().join("public");
        export_oci_layout(&image, &export, "test").unwrap();
        assert_ne!(inode, fs::metadata(export.join(path)).unwrap().ino());
        assert_eq!(1, fs::metadata(source).unwrap().nlink());
    }

    #[test]
    fn cached_exports_reuse_identical_metadata_and_replace_links() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let image = fake_image(&dir);
        let layout = dir.path().join("layout");
        let export = || export_oci_layout(&image, &layout, "same").unwrap();
        export();
        let index = layout.join("index.json");
        let blobs = layout.join("blobs/sha256");
        let idx: Value = serde_json::from_slice(&fs::read(&index).unwrap()).unwrap();
        let manifest = idx["manifests"][0]["digest"].as_str().unwrap();
        let paths = [
            blobs.join(image.config_hex().unwrap()),
            blobs.join(&manifest[7..]),
            layout.join("oci-layout"),
            index,
        ];
        let originals = paths.each_ref().map(|path| fs::read(path).unwrap());
        let opened = paths.each_ref().map(|path| File::open(path).unwrap());
        export();
        for (path, file) in paths.iter().zip(&opened) {
            assert_eq!(
                path.metadata().unwrap().ino(),
                file.metadata().unwrap().ino()
            );
        }

        // Repair same-length corruption, truncation and links whose bytes
        // already match. Do not change the linked files outside the layout.
        fs::write(&paths[0], vec![0; originals[0].len()]).unwrap();
        fs::write(&paths[1], b"").unwrap();
        let marker = dir.path().join("marker");
        fs::rename(&paths[2], &marker).unwrap();
        symlink(&marker, &paths[2]).unwrap();
        let alias = dir.path().join("alias");
        fs::hard_link(&paths[3], &alias).unwrap();
        export();
        for (path, expected) in paths.iter().zip(&originals) {
            let meta = path.symlink_metadata().unwrap();
            assert!(meta.is_file() && meta.nlink() == 1);
            assert_eq!(&fs::read(path).unwrap(), expected);
        }
        assert_eq!(fs::read(marker).unwrap(), originals[2]);
        assert_eq!(fs::read(alias).unwrap(), originals[3]);
    }

    #[test]
    fn metadata_match_checks_the_last_partial_chunk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config");
        let mut config = vec![b'a'; 16_385];
        fs::write(&path, &config).unwrap();
        assert!(same_metadata(&path, &config));
        *config.last_mut().unwrap() = b'b';
        assert!(!same_metadata(&path, &config));
    }

    #[test]
    fn repeated_export_repairs_bad_blobs_and_replaces_index_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let image = fake_image(&dir);
        let layout = dir.path().join("layout");
        let layer = &image.layers[0];
        let target = layout
            .join("blobs/sha256")
            .join(layer.digest_hex().unwrap());
        export_oci_layout(&image, &layout, "first").unwrap();
        let index = layout.join("index.json");
        let original = fs::read(&index).unwrap();
        let old_index = File::open(&index).unwrap();
        for bad in [vec![0; layer.size as usize], Vec::new()] {
            fs::write(&target, bad).unwrap();
            export_oci_layout(&image, &layout, "second").unwrap();
            assert!(layer.matches_file(&target));
        }
        let mut previous = Vec::new();
        (&old_index).read_to_end(&mut previous).unwrap();
        assert_eq!(previous, original);
        assert_ne!(fs::read(&index).unwrap(), original);
        let verified = File::open(&target).unwrap();
        export_oci_layout(&image, &layout, "second").unwrap();
        assert_eq!(
            verified.metadata().unwrap().ino(),
            target.metadata().unwrap().ino()
        );
    }

    #[test]
    fn failed_export_never_publishes_partial_contents() {
        let dir = tempfile::tempdir().unwrap();
        let mut image = fake_image(&dir);
        let layout = dir.path().join("layout");
        export_oci_layout(&image, &layout, "good").unwrap();
        let index = layout.join("index.json");
        let original = fs::read(&index).unwrap();
        // Simulate a failed write before the final rename.
        assert!(
            publish(&index, |out| {
                out.write_all(b"{")?;
                Err(io::Error::from(io::ErrorKind::StorageFull).into())
            })
            .is_err()
        );
        assert_eq!(fs::read(&index).unwrap(), original);
        let mut layer = image.layers[0].clone();
        layer.digest = format!("sha256:{}", "0".repeat(64));
        fs::write(image.blob_path(&layer.digest), vec![0; layer.size as usize]).unwrap();
        let target = layout
            .join("blobs/sha256")
            .join(layer.digest_hex().unwrap());
        image.layers.push(layer);
        let err = export_oci_layout(&image, &layout, "bad").unwrap_err();
        assert!(err.to_string().contains("digest verification"));
        assert!(!target.exists());
        assert_eq!(fs::read(index).unwrap(), original);
    }

    #[test]
    fn writes_oci_layout_and_bundle_archives() {
        let dir = tempfile::tempdir().unwrap();
        let image = fake_image(&dir);
        let layout = dir.path().join("layout");
        export_oci_layout(&image, &layout, "example/app:test").unwrap();
        let index: Value =
            serde_json::from_slice(&fs::read(layout.join("index.json")).unwrap()).unwrap();
        let manifest_hex = index["manifests"][0]["digest"]
            .as_str()
            .unwrap()
            .strip_prefix("sha256:")
            .unwrap();
        assert!(layout.join("blobs/sha256").join(manifest_hex).is_file());
        assert_eq!(
            index["manifests"][0]["annotations"]["org.opencontainers.image.ref.name"],
            "example/app:test"
        );

        let staging = dir.path().join("staging");
        let bundle = export_bundle(&image, &staging).unwrap();
        assert!(bundle.ends_with(format!("{}.tar", image.config_hex().unwrap())));
        let mut archive = tar::Archive::new(File::open(&bundle).unwrap());
        let names: Vec<String> = archive
            .entries()
            .unwrap()
            .map(|e| e.unwrap().path().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["manifest.json", "config.json", "layers/0.tar"]);

        let docker = dir.path().join("docker.tar");
        export_docker_archive(&image, &docker, &["example/app:test".into()]).unwrap();
        let mut archive = tar::Archive::new(File::open(&docker).unwrap());
        let manifest = archive.entries().unwrap().next().unwrap().unwrap();
        let value: Value = serde_json::from_reader(manifest).unwrap();
        assert_eq!(value[0]["RepoTags"][0], "example/app:test");
        assert_eq!(value[0]["Layers"][0], "layers/0.tar");
    }
}
