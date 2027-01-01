//! Docker image save can put its manifest last, include legacy compatibility
//! files and name members by digest. Copy only the declared bytes into Roka's
//! strict single-image transport. Archive names are never filesystem paths.
use crate::Result;
use serde::Deserialize;
use std::{
    collections::HashMap,
    io::{Read, Seek, SeekFrom, Write},
};
use tempfile::NamedTempFile;

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Manifest {
    config: String,
    layers: Vec<String>,
}

fn append(
    builder: &mut tar::Builder<impl Write + Seek>,
    name: &str,
    size: u64,
    mut data: impl Read,
) -> Result<()> {
    let mut header = tar::Header::new_ustar();
    header.set_size(size);
    header.set_mode(0o644);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(0);
    let mut entry = builder.append_writer(&mut header, name)?;
    if std::io::copy(&mut data, &mut entry)? != size {
        return Err("truncated Docker image archive".into());
    }
    entry.finish()?;
    Ok(())
}

pub(super) fn normalize(mut source: NamedTempFile) -> Result<NamedTempFile> {
    const MAX_METADATA: u64 = 16 << 20;
    const MAX_CONTENT: u64 = 512 << 20;
    let mut files = HashMap::new();
    source.rewind()?;
    let mut tar = tar::Archive::new(&mut source);
    for (i, entry) in tar.entries_with_seek()?.raw(true).enumerate() {
        if i >= 8192 {
            return Err("too many Docker archive members".into());
        }
        let entry = entry?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry.path_bytes();
        let path = path.strip_prefix(b"./").unwrap_or(&path);
        if files
            .insert(path.to_vec(), (entry.raw_file_position(), entry.size()))
            .is_some()
        {
            return Err("duplicate Docker archive member".into());
        }
    }
    let member = |name: &str| {
        files
            .get(name.strip_prefix("./").unwrap_or(name).as_bytes())
            .copied()
            .ok_or("missing Docker archive member")
    };
    let (offset, size) = member("manifest.json")?;
    if size > MAX_METADATA {
        return Err("Docker manifest too large".into());
    }
    source.seek(SeekFrom::Start(offset))?;
    let [image]: [Manifest; 1] = serde_json::from_reader((&mut source).take(size))
        .map_err(|_| "expected a single Docker image, select one platform and tag")?;
    if image.layers.len() > 1024 {
        return Err("too many Docker image layers".into());
    }
    let layers: Vec<_> = (0..image.layers.len())
        .map(|n| format!("layers/{n}.tar"))
        .collect();
    let manifest = serde_json::to_vec(
        &serde_json::json!([{"Config":"config.json","RepoTags":[],"Layers":layers}]),
    )?;
    let mut output = NamedTempFile::new()?;
    let mut builder = tar::Builder::new(&mut output);
    append(
        &mut builder,
        "manifest.json",
        manifest.len() as u64,
        &manifest[..],
    )?;
    let mut remaining = MAX_CONTENT + MAX_METADATA;
    for (from, to) in std::iter::once((&image.config, "config.json"))
        .chain(image.layers.iter().zip(layers.iter().map(String::as_str)))
    {
        let (offset, size) = member(from)?;
        remaining = remaining
            .checked_sub(size)
            .ok_or("Docker image exceeds the local archive limit")?;
        source.seek(SeekFrom::Start(offset))?;
        append(&mut builder, to, size, (&mut source).take(size))?;
    }
    builder.into_inner()?;
    Ok(output)
}
