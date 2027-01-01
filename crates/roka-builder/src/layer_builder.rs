use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::{fmt, fs};

use serde_json::json;

use crate::copy::{self, CopyMode};
use crate::copy_stream::{CopyData, CopyHint, CopyTarget, CopyWriter};
use crate::dockerignore::DockerIgnore;
use crate::layer::{self, LinkTracker};
use crate::store::{CacheKind, Layer, LayerCompression, Store};
use crate::tarwrite::{Entry, TarWriter};
use crate::unpack::IdMap2;
use crate::{BuildError, Result};

/// A reproducible filesystem layer assembled from bytes and local paths.
///
/// Destinations are relative to the image root, with an optional leading slash.
/// The build rejects duplicate paths, paths below files or symlinks, reserved
/// whiteout names and `.` or `..` components. Use separate layers to overwrite
/// entries. Parents are created with mode `0o755`. All entries belong to UID
/// and GID zero and have modification time zero.
///
/// Inputs are sorted by destination. Clones share byte buffers, and local
/// sources are read at build time.
#[derive(Clone, Default)]
#[must_use]
pub struct LayerBuilder {
    inputs: Vec<(String, Input)>,
}

#[derive(Clone)]
enum Input {
    Data(Arc<Vec<u8>>, u32),
    // A mode selects a regular file. Directory trees retain their modes.
    Path(PathBuf, Option<u32>),
}

impl fmt::Debug for LayerBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LayerBuilder")
            .field("entries", &self.inputs.len())
            .finish_non_exhaustive()
    }
}

impl LayerBuilder {
    /// Start a layer. At least one entry is required at build time.
    pub fn new() -> Self {
        Self::default()
    }

    /// Write bytes directly to a regular file with Unix permissions such as
    /// `0o644`. Passing a `Vec<u8>` transfers its buffer without copying it.
    pub fn data(
        mut self,
        destination: impl Into<String>,
        bytes: impl Into<Vec<u8>>,
        mode: u32,
    ) -> Self {
        self.inputs.push((
            destination.into(),
            Input::Data(Arc::new(bytes.into()), mode),
        ));
        self
    }

    /// Stream a local regular file into the layer with the given Unix
    /// permissions, for example `0o755` for an executable.
    pub fn file(
        mut self,
        source: impl Into<PathBuf>,
        destination: impl Into<String>,
        mode: u32,
    ) -> Self {
        self.inputs
            .push((destination.into(), Input::Path(source.into(), Some(mode))));
        self
    }

    /// Copy a local directory recursively, preserving modes and links within
    /// the tree. A destination of `/` adds its contents at the image root.
    /// This includes hidden files and applies no ignore rules. The builder's
    /// cache must be outside the source tree.
    pub fn directory(mut self, source: impl Into<PathBuf>, destination: impl Into<String>) -> Self {
        self.inputs
            .push((destination.into(), Input::Path(source.into(), None)));
        self
    }

    fn ordered(&self) -> Result<BTreeMap<&str, &Input>> {
        let mut inputs = BTreeMap::new();
        for (path, input) in &self.inputs {
            let mut dest = path.strip_prefix('/').unwrap_or(path);
            match input {
                Input::Path(_, None) => dest = dest.strip_suffix('/').unwrap_or(dest),
                Input::Data(_, mode) | Input::Path(_, Some(mode)) => {
                    if *mode > 0o7777 {
                        return Err(BuildError::new(format!(
                            "invalid mode {mode:#o} for '{path}'"
                        )));
                    }
                }
            }
            if path != "/" || !matches!(input, Input::Path(_, None)) {
                layer::validate_dest_path(dest)?;
            }
            if inputs.insert(dest, input).is_some() {
                return Err(BuildError::new(format!("duplicate layer path '/{dest}'")));
            }
        }
        Ok(inputs)
    }

    pub(crate) fn build(
        &self,
        store: &Store,
        compression: LayerCompression,
        no_cache: bool,
    ) -> Result<Layer> {
        self.build_filtered(store, compression, no_cache, None)
    }

    pub(crate) fn build_filtered(
        &self,
        store: &Store,
        compression: LayerCompression,
        no_cache: bool,
        ignore: Option<&DockerIgnore>,
    ) -> Result<Layer> {
        let inputs = self.ordered()?;
        // The encoder creates a temporary blob immediately. A recursive walk
        // through the store could read its own output and unrelated cache data.
        for input in inputs.values() {
            if let Input::Path(source, None) = input {
                let path = fs::canonicalize(source)
                    .map_err(|e| BuildError::new(format!("inspect {}: {e}", source.display())))?;
                if fs::canonicalize(store.root())?.starts_with(path) {
                    return Err(BuildError::new(format!(
                        "layer source {} contains the builder cache",
                        source.display()
                    )));
                }
            }
        }
        // A destination match only predicts reuse. Hash the current normalized
        // tar in full before accepting a cached layer, just as for COPY --link.
        let hint_key = (!no_cache).then(|| {
            compression.cache_key(&json!([
                "layer-inputs-v1",
                inputs.keys().collect::<Vec<_>>()
            ]))
        });
        let mut previous = hint_key
            .as_ref()
            .and_then(|key| store.read_copy_destination(key))
            .map(|(_, hints)| hints)
            .unwrap_or_default();
        let target = CopyTarget {
            store,
            compression,
            staging_dir: None,
        };
        let emit = |probe| {
            let out = CopyWriter::new(target, probe, !no_cache, &previous)?;
            write_inputs(&inputs, out, ignore)
        };
        let mut scratch = emit(!previous.is_empty())?;
        let diff_id = scratch.diff_id();
        let checkpoints = scratch.take_checkpoints();
        let key = checkpoints
            .as_ref()
            .map(|_| compression.linked_copy_key(&diff_id));
        let layer = if let Some(key) = &key
            && let Some(layer) = store.cached_copy(key, &diff_id, compression)
        {
            layer
        } else {
            let layer = match scratch.materialize(&diff_id, || emit(false))? {
                CopyData::Compressed(encoder) => store.finish_layer(*encoder, &diff_id)?,
                // A previously large layer may now fit in a single probe.
                CopyData::Tar(tempfile::SpooledData::InMemory(bytes)) => {
                    store.store_layer_from_reader(bytes, &diff_id, compression)?
                }
                CopyData::Tar(tempfile::SpooledData::OnDisk(_)) => {
                    return Err(BuildError::new("unexpected staged layer on disk"));
                }
            };
            if let Some(key) = &key {
                store.write_step(key, Some(&layer), CacheKind::Application)?;
            }
            layer
        };
        if let Some((key, checkpoints)) = hint_key.zip(checkpoints)
            && CopyHint::update(&layer, checkpoints, &mut previous)
        {
            store.write_copy_destination(&key, previous)?;
        }
        Ok(layer)
    }
}

fn write_inputs<W: Write>(
    inputs: &BTreeMap<&str, &Input>,
    out: W,
    ignore: Option<&DockerIgnore>,
) -> Result<W> {
    let mut writer = TarWriter::new(out);
    let mut seen =
        (inputs.len() > 1 || ignore.is_some_and(DockerIgnore::has_includes)).then(BTreeMap::new);
    let mut emitted = 0;
    for (&dest, &input) in inputs {
        // Parents sort before children. A single directory tree has unique
        // paths, so only multiple inputs require tracking the emitted names.
        if let Some(paths) = &seen
            && (paths.contains_key(dest)
                || dest
                    .match_indices('/')
                    .any(|(i, _)| paths.get(&dest[..i]) == Some(&false)))
        {
            return Err(BuildError::new(format!("conflicting layer path '/{dest}'")));
        }
        match input {
            Input::Data(bytes, mode) => {
                copy::emit_link_parents(&mut writer, dest, None, 0o755, &mut seen)?;
                writer.write_file(
                    &Entry {
                        path: dest.to_owned(),
                        mode: *mode,
                        size: bytes.len() as u64,
                        ..Default::default()
                    },
                    bytes.as_slice(),
                )?;
                if let Some(paths) = &mut seen {
                    paths.insert(dest.to_owned(), false);
                }
                emitted += 1;
            }
            Input::Path(source, mode) => {
                let meta = fs::symlink_metadata(source)
                    .map_err(|e| BuildError::new(format!("inspect {}: {e}", source.display())))?;
                if mode.is_some() && !meta.is_file() {
                    return Err(BuildError::new(format!(
                        "expected a regular file at {}",
                        source.display()
                    )));
                }
                if mode.is_none() && !meta.is_dir() {
                    return Err(BuildError::new(format!(
                        "expected a directory at {}",
                        source.display()
                    )));
                }
                copy::emit_source(
                    &mut writer,
                    &mut LinkTracker::new(),
                    source,
                    "",
                    "",
                    dest,
                    &CopyMode {
                        linked: true,
                        owner: None,
                        mode: mode.map(crate::chmod::Chmod::Octal).as_ref(),
                        directory_mode: None,
                        parents: None,
                        preserve_owner: false,
                        ignore,
                        exclude: None,
                    },
                    IdMap2 { uids: 1, gids: 1 },
                    &mut emitted,
                    &mut seen,
                )?;
            }
        }
    }
    if emitted == 0 && ignore.is_none() {
        return Err(BuildError::new("empty filesystem layer"));
    }
    Ok(writer.finish()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

    fn render(layer: LayerBuilder) -> Result<Vec<u8>> {
        write_inputs(&layer.ordered()?, Vec::new(), None)
    }

    #[test]
    fn bytes_files_and_trees_share_parents_in_a_stable_order() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let tree = temp.path().join("tree");
        let bin = temp.path().join("bin");
        fs::create_dir(&tree)?;
        fs::set_permissions(&tree, fs::Permissions::from_mode(0o750))?;
        fs::write(tree.join(".config"), b"config")?;
        fs::write(&bin, b"program")?;
        let contents = render(
            LayerBuilder::new()
                .data("/app/share/bytes", b"\0\xff", 0o640)
                .directory(&tree, "/app/share/")
                .file(&bin, "/app/run", 0o755),
        )?;
        assert_eq!(
            contents,
            render(
                LayerBuilder::new()
                    .file(&bin, "app/run", 0o755)
                    .directory(&tree, "app/share")
                    .data("app/share/bytes", vec![0, 255], 0o640)
            )?
        );
        let mut tar = tar::Archive::new(contents.as_slice());
        let mut names = Vec::new();
        for entry in tar.entries()? {
            let mut entry = entry?;
            let path = entry.path()?.display().to_string();
            let header = entry.header();
            assert_eq!((header.uid()?, header.gid()?, header.mtime()?), (0, 0, 0));
            let mode = header.mode()?;
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes)?;
            match path.as_str() {
                "app" => assert_eq!(mode, 0o755),
                "app/run" => assert_eq!((mode, bytes.as_slice()), (0o755, &b"program"[..])),
                "app/share" => assert_eq!(mode, 0o750),
                "app/share/.config" => assert_eq!(bytes, b"config"),
                "app/share/bytes" => assert_eq!((mode, bytes.as_slice()), (0o640, &b"\0\xff"[..])),
                _ => panic!("unexpected path {path}"),
            }
            names.push(path);
        }
        assert_eq!(
            names,
            [
                "app",
                "app/run",
                "app/share",
                "app/share/.config",
                "app/share/bytes"
            ]
        );
        Ok(())
    }

    #[test]
    fn tree_at_root_preserves_links_and_rejects_conflicts() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path();
        fs::write(dir.join("a"), b"example")?;
        fs::hard_link(dir.join("a"), dir.join("b"))?;
        symlink("missing", dir.join("c"))?;
        let layer = LayerBuilder::new().directory(dir, "/");
        let mut tar = tar::Archive::new(std::io::Cursor::new(render(layer.clone())?));
        let mut entries = tar.entries()?;
        assert_eq!(entries.next().unwrap()?.path_bytes(), &b"a"[..]);
        let hardlink = entries.next().unwrap()?;
        assert!(hardlink.header().entry_type().is_hard_link());
        assert_eq!(hardlink.link_name_bytes().unwrap(), &b"a"[..]);
        let symlink = entries.next().unwrap()?;
        assert!(symlink.header().entry_type().is_symlink());
        assert_eq!(symlink.link_name_bytes().unwrap(), &b"missing"[..]);
        assert!(entries.next().is_none());
        for path in ["/a", "b", "/c/file"] {
            assert!(render(layer.clone().data(path, b"x", 0o644)).is_err());
        }
        Ok(())
    }

    #[test]
    fn rejects_invalid_paths_modes_and_source_types() -> Result<()> {
        for path in [
            "", "/", "//a", "a//b", "/a/", "./x", "a/../b", "a\0b", "/a/.wh.b",
        ] {
            assert!(
                render(LayerBuilder::new().data(path, b"", 0)).is_err(),
                "{path}"
            );
        }
        let temp = tempfile::tempdir()?;
        let dir = temp.path();
        assert!(render(LayerBuilder::new()).is_err());
        assert!(render(LayerBuilder::new().directory(dir, "/")).is_err());
        assert!(render(LayerBuilder::new().file(dir, "/file", 0o600)).is_err());
        fs::write(dir.join("file"), b"data")?;
        assert!(render(LayerBuilder::new().directory(dir.join("file"), "/")).is_err());
        assert!(render(LayerBuilder::new().data("x", b"", 0o10000)).is_err());
        let file = LayerBuilder::new().data("x", b"", 0);
        assert!(render(file.clone().data("/x", b"", 0)).is_err());
        assert!(render(file.data("/x/y", b"", 0)).is_err());
        Ok(())
    }

    #[test]
    fn directory_cannot_include_the_build_cache() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let store = Store::new(temp.path().join("cache"))?;
        let layer = LayerBuilder::new().directory(temp.path(), "/");
        let err = layer
            .build(&store, LayerCompression::Zstd, true)
            .unwrap_err();
        assert!(err.to_string().contains("contains the builder cache"));
        Ok(())
    }

    #[test]
    fn cached_layers_track_content_and_recover_from_damage() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let store = Store::new(temp.path().join("store"))?;
        let path = temp.path().join("source");
        let layer = LayerBuilder::new().file(&path, "/payload", 0o644);
        for compression in [LayerCompression::Zstd, LayerCompression::Gzip] {
            let mut bytes = vec![7; 300 * 1024];
            fs::write(&path, &bytes)?;
            let original = layer.build(&store, compression, false)?;
            let blob = store.blob_path(&original.digest);
            let inode = fs::metadata(&blob)?.ino();
            assert_eq!(layer.build(&store, compression, false)?, original);
            assert_eq!(fs::metadata(&blob)?.ino(), inode);
            fs::write(&blob, b"broken")?;
            assert_eq!(layer.build(&store, compression, false)?, original);
            assert!(store.verify_blob(&original));
            bytes[260 * 1024] = 8;
            fs::write(&path, &bytes)?;
            let edited = layer.build(&store, compression, false)?;
            assert_ne!(edited.diff_id, original.diff_id);
            assert_eq!(edited, layer.build(&store, compression, true)?);
            fs::write(&path, b"short")?;
            assert_eq!(
                layer.build(&store, compression, false)?,
                layer.build(&store, compression, true)?
            );
        }
        Ok(())
    }
}
