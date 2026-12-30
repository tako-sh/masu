//! Single-image transport. Only digest-derived blob names reach the staging
//! directory. The normal admission path authenticates their contents before use.
use super::{
    admission::{METADATA, STORED, stream, write_json},
    check, parse_id, sha,
};
use oci_spec::image::{Descriptor, Digest, ImageManifest, MediaType};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest as _, Sha256};
use std::{
    fs::{self, File},
    io::{Error, Read, Result, Seek, Take, Write},
    path::Path,
};

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase", deny_unknown_fields)]
struct Bundle {
    config: String,
    repo_tags: Vec<String>,
    layers: Vec<String>,
}

fn json_member(entry: &mut tar::Entry<'_, Take<File>>, name: &str) -> Result<Vec<u8>> {
    let path = entry.path_bytes();
    check(
        entry.header().entry_type().is_file()
            && path.strip_prefix(b"./").unwrap_or(&path) == name.as_bytes()
            && entry.size() <= METADATA,
        "invalid archive metadata member",
    )?;
    let mut data = Vec::new();
    entry.read_to_end(&mut data)?;
    check(
        data.len() as u64 == entry.size(),
        "truncated archive metadata",
    )?;
    Ok(data)
}

fn put(objects: &Path, data: &[u8], media: MediaType) -> Result<Descriptor> {
    let hex = sha(data);
    fs::write(objects.join(&hex), data)?;
    Ok(Descriptor::new(
        media,
        data.len() as u64,
        format!("sha256:{hex}")
            .parse::<Digest>()
            .map_err(Error::other)?,
    ))
}

// The deployment import path supplies a pinned config and intentionally
// accepts only the original tagless Docker-save format. User loads may also
// supply a single-manifest OCI layout archive. Neither adopts embedded tags.
pub(super) fn convert(file: File, layout: &Path, expected: Option<&str>) -> Result<String> {
    let expected = expected.map(parse_id).transpose()?;
    let meta = file.metadata()?;
    let limit = if expected.is_some() {
        STORED
    } else {
        STORED + 3 * METADATA + (2 << 20)
    };
    check(
        meta.is_file() && (1024..=limit).contains(&meta.len()) && meta.len() % 512 == 0,
        "invalid image archive size",
    )?;
    let objects = layout.join("blobs/sha256");
    fs::create_dir_all(&objects)?;
    let mut archive = tar::Archive::new(file.take(meta.len()));
    let mut entries = archive.entries()?.raw(true).peekable();
    let pin = if expected.is_some()
        || matches!(entries.peek(), Some(Ok(e)) if e.path_bytes() == &b"manifest.json"[..])
    {
        docker(entries, layout, &objects, expected, meta.len())?
    } else {
        oci(entries, &objects)?
    };
    // tar stops at the first zero block. Require the second terminator and
    // consume any extra zero padding, with the original file length as a cap.
    let mut tail = archive.into_inner();
    check(tail.limit() >= 512, "truncated image archive")?;
    let mut buf = [0; 8192];
    loop {
        let n = tail.read(&mut buf)?;
        if n == 0 {
            break;
        }
        check(
            buf[..n].iter().all(|&b| b == 0),
            "trailing image archive data",
        )?;
    }
    check(tail.limit() == 0, "truncated image archive")?;
    Ok(pin)
}

type Members<'a> = std::iter::Peekable<tar::Entries<'a, Take<File>>>;

fn docker(
    mut entries: Members<'_>,
    layout: &Path,
    objects: &Path,
    expected: Option<&str>,
    len: u64,
) -> Result<String> {
    let mut next = || {
        entries
            .next()
            .ok_or_else(|| Error::other("incomplete Docker-save archive"))?
    };
    let [bundle]: [Bundle; 1] =
        serde_json::from_slice(&json_member(&mut next()?, "manifest.json")?)?;
    check(
        bundle.config == "config.json"
            && (expected.is_none() || bundle.repo_tags.is_empty())
            && bundle.layers.len() <= 1024,
        "invalid Docker-save manifest",
    )?;
    let config = json_member(&mut next()?, "config.json")?;
    check(
        expected.is_none_or(|id| sha(&config) == id),
        "Docker-save config digest mismatch",
    )?;
    let config = put(objects, &config, MediaType::ImageConfig)?;
    let mut layers = Vec::new();
    for (index, name) in bundle.layers.iter().enumerate() {
        let mut entry = next()?;
        check(
            name == &format!("layers/{index}.tar")
                && entry.header().entry_type().is_file()
                && entry.path()? == Path::new(name)
                && (4..=len).contains(&entry.size()),
            "invalid Docker-save layer member",
        )?;
        let mut output = tempfile::NamedTempFile::new_in(layout)?;
        let mut prefix = [0; 4];
        entry.read_exact(&mut prefix)?;
        let media = match prefix {
            [0x28, 0xb5, 0x2f, 0xfd] => MediaType::ImageLayerZstd,
            [0x1f, 0x8b, _, _] => MediaType::ImageLayerGzip,
            _ => MediaType::ImageLayer,
        };
        let mut hash = Sha256::new();
        hash.update(prefix);
        output.write_all(&prefix)?;
        let mut buf = [0; 65536];
        loop {
            let n = entry.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hash.update(&buf[..n]);
            output.write_all(&buf[..n])?;
        }
        check(
            output.as_file().metadata()?.len() == entry.size(),
            "truncated Docker-save layer",
        )?;
        let hex = hex::encode(hash.finalize());
        output.persist(objects.join(&hex)).map_err(|e| e.error)?;
        layers.push(Descriptor::new(
            media,
            entry.size(),
            format!("sha256:{hex}")
                .parse::<Digest>()
                .map_err(Error::other)?,
        ));
    }
    check(entries.next().is_none(), "unexpected Docker-save member")?;
    let descriptor = write_json(
        objects,
        &json!({
            "schemaVersion":2,"mediaType":MediaType::ImageManifest,"config":config,"layers":layers
        }),
        MediaType::ImageManifest,
    )?;
    Ok(descriptor.digest().to_string())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Index {
    schema_version: u8,
    manifests: [Descriptor; 1],
}

fn oci(entries: Members<'_>, objects: &Path) -> Result<String> {
    let mut layout = false;
    let mut manifest = None;
    for (i, entry) in entries.enumerate() {
        let mut entry = entry?;
        check(i < 1032, "too many OCI archive entries")?;
        let path = entry.path_bytes();
        let path = path.strip_prefix(b"./").unwrap_or(&path);
        if entry.header().entry_type().is_dir() {
            check(
                matches!(
                    path,
                    b"" | b"blobs/" | b"blobs/sha256/" | b"blobs" | b"blobs/sha256"
                ),
                "unexpected OCI directory",
            )?;
            continue;
        }
        check(entry.header().entry_type().is_file(), "expected OCI file")?;
        match path {
            b"oci-layout" if !layout => {
                let version: serde_json::Value =
                    serde_json::from_slice(&json_member(&mut entry, "oci-layout")?)?;
                check(
                    version["imageLayoutVersion"] == "1.0.0",
                    "unsupported OCI layout",
                )?;
                layout = true;
            }
            b"index.json" if manifest.is_none() => {
                let index: Index = serde_json::from_slice(&json_member(&mut entry, "index.json")?)
                    .map_err(|_| {
                        Error::other("expected an OCI archive with a single image manifest")
                    })?;
                check(index.schema_version == 2, "invalid OCI image index")?;
                let [desc] = index.manifests;
                manifest = Some(desc);
            }
            _ => {
                let hex = path
                    .strip_prefix(b"blobs/sha256/")
                    .and_then(|s| std::str::from_utf8(s).ok())
                    .filter(|s| crate::valid_id(s))
                    .ok_or_else(|| Error::other("unexpected OCI archive member"))?;
                let mut file = File::create_new(objects.join(hex))?;
                let n = std::io::copy(&mut entry, &mut file)?;
                check(n == entry.size(), "truncated OCI blob")?;
            }
        }
    }
    let manifest = manifest.ok_or_else(|| Error::other("missing OCI image index"))?;
    let pin = manifest.digest().to_string();
    check(
        layout
            && manifest.size() <= METADATA
            && manifest.urls().is_none()
            && fs::metadata(objects.join(parse_id(&pin)?))?.len() == manifest.size(),
        "invalid OCI manifest descriptor",
    )?;
    Ok(pin)
}

fn header() -> tar::Header {
    let mut header = tar::Header::new_ustar();
    header.set_mode(0o644);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(0);
    header
}

pub(super) fn save(image: &super::Image, stage: &Path) -> Result<File> {
    let (dir, raw) = image.transport()?;
    let hex = parse_id(&image.source_digest)?;
    let manifest: ImageManifest = serde_json::from_slice(&raw)?;
    check(
        manifest.config().digest().as_ref() == image.id,
        "stored manifest config mismatch",
    )?;
    let index = serde_json::to_vec(&json!({
        "schemaVersion":2,
        "manifests":[{
            "mediaType": manifest.media_type().as_ref().unwrap_or(&MediaType::ImageManifest),
            "digest": image.source_digest,
            "size":raw.len()
        }]
    }))?;
    let mut tar = tar::Builder::new(tempfile::tempfile_in(stage)?);
    let mut append = |name: &str, data: &[u8]| {
        let mut h = header();
        h.set_size(data.len() as u64);
        tar.append_data(&mut h, name, data)
    };
    append("oci-layout", br#"{"imageLayoutVersion":"1.0.0"}"#)?;
    append("index.json", &index)?;
    append(&format!("blobs/sha256/{hex}"), &raw)?;
    let mut seen = std::collections::HashSet::new();
    for blob in std::iter::once(manifest.config()).chain(manifest.layers()) {
        let hex = parse_id(blob.digest().as_ref())?;
        if !seen.insert(hex) {
            continue;
        }
        let input = File::open(dir.join(hex))?;
        let mut h = header();
        let mut out = tar.append_writer(&mut h, format!("blobs/sha256/{hex}"))?;
        let n = stream(input, &mut out, blob.size(), blob.digest().as_ref())?;
        check(n == blob.size(), "stored blob length mismatch")?;
        out.finish()?;
    }
    let mut file = tar.into_inner()?;
    file.rewind()?;
    Ok(file)
}
