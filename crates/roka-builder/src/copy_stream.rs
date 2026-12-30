//! Hash the normalized COPY tar while deciding how much of it to keep.
//! A prefix probe normally holds just one block. After an edit we can
//! recover earlier blocks from the previous layer without walking the source
//! again. The receipt is a hint only. Check the recovered bytes against the
//! full SHA-256 of the prefix read from the current context before using them.
use std::fs::File;
use std::io::{self, BufWriter, Read, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::store::{Layer, LayerCompression, LayerEncoder, Store, validate_digest};
use crate::{BuildError, Result};

const COPY_CACHE_MIN: u64 = 128 * 1024;
// Bound the receipt even for very large inputs. Past 1 GiB use the same
// hash-only fallback as a file probe if we haven't found an edit yet.
const MAX_CHECKPOINTS: usize = 8192;
const MAX_REVISIONS: usize = 16;

// Keep recent revisions so switching back to a cached version can also
// skip compression. Hints never own blobs or authorize cache hits.
#[derive(Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct CopyHint {
    pub digest: String,
    pub checkpoints: Vec<u32>,
}

impl CopyHint {
    pub(crate) fn update(layer: &Layer, checkpoints: Vec<u32>, history: &mut Vec<Self>) -> bool {
        let hint = Self {
            digest: layer.digest.clone(),
            checkpoints,
        };
        if history.contains(&hint) {
            return false;
        }
        hint.remember(history);
        true
    }

    pub(crate) fn remember(self, history: &mut Vec<Self>) {
        // At most 64 KiB of checkpoint words in memory per destination.
        history.insert(0, self);
        history.truncate(MAX_REVISIONS);
        let mut words = 0;
        history.retain(|hint| {
            words += hint.checkpoints.len();
            words <= 2 * MAX_CHECKPOINTS
        });
    }
}

struct Prefix<'a> {
    digest: &'a str,
    length: u64,
    hash: [u8; 32],
}

#[derive(Clone, Copy)]
pub(crate) struct CopyTarget<'a> {
    pub store: &'a Store,
    pub compression: LayerCompression,
    // A merge needs a seekable tar. Independent layers can stream directly.
    pub staging_dir: Option<&'a Path>,
}

impl CopyTarget<'_> {
    fn open(self) -> Result<Scratch> {
        if let Some(dir) = self.staging_dir {
            let spool = tempfile::spooled_tempfile_in(8 * 1024 * 1024, dir);
            Ok(Scratch::Stage(BufWriter::with_capacity(128 * 1024, spool)))
        } else {
            Ok(Scratch::Compress(Box::new(
                self.store.layer_encoder(self.compression)?,
            )))
        }
    }
}

enum Scratch {
    Probe(Vec<u8>),
    HashOnly,
    Stage(BufWriter<tempfile::SpooledTempFile>),
    Compress(Box<LayerEncoder>),
}

pub(crate) enum CopyData {
    Tar(tempfile::SpooledData),
    Compressed(Box<LayerEncoder>),
}

impl Write for Scratch {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        match self {
            Self::Probe(block) => {
                block.extend_from_slice(data);
                Ok(data.len())
            }
            Self::HashOnly => Ok(data.len()),
            Self::Compress(encoder) => encoder.write(data),
            Self::Stage(spool) if spool.get_ref().is_rolled() => spool.write(data),
            // Until the first spill the outer write buffer is empty.
            Self::Stage(spool) => spool.get_mut().write(data),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        // Only finish_layer ends the compressed stream. Flushing here
        // would change the blob relative to a staged COPY.
        if let Self::Stage(spool) = self {
            spool.flush()?;
        }
        Ok(())
    }
}

impl Scratch {
    fn into_data(self) -> io::Result<Option<CopyData>> {
        match self {
            Self::Probe(prefix) => Ok(Some(CopyData::Tar(tempfile::SpooledData::InMemory(
                io::Cursor::new(prefix),
            )))),
            Self::HashOnly => Ok(None),
            Self::Compress(encoder) => Ok(Some(CopyData::Compressed(encoder))),
            Self::Stage(spool) => Ok(Some(CopyData::Tar(
                spool.into_inner().map_err(|e| e.into_error())?.into_inner(),
            ))),
        }
    }
}

pub(crate) struct CopyWriter<'a> {
    target: CopyTarget<'a>,
    previous: &'a [CopyHint],
    scratch: Scratch,
    hash: Sha256,
    length: u64,
    checkpoints: Option<Vec<u32>>,
    prefix: Option<Prefix<'a>>,
}

impl<'a> CopyWriter<'a> {
    pub(crate) fn new(
        target: CopyTarget<'a>,
        probe: bool,
        track_prefixes: bool,
        previous: &'a [CopyHint],
    ) -> Result<Self> {
        Ok(Self {
            target,
            previous,
            scratch: if probe {
                Scratch::Probe(Vec::new())
            } else {
                target.open()?
            },
            hash: Sha256::new(),
            length: 0,
            checkpoints: track_prefixes.then(Vec::new),
            prefix: None,
        })
    }

    pub(crate) fn diff_id(&self) -> String {
        format!("sha256:{}", hex::encode(self.hash.clone().finalize()))
    }

    pub(crate) fn cacheable(&self) -> bool {
        self.length >= COPY_CACHE_MIN
    }

    pub(crate) fn take_checkpoints(&mut self) -> Option<Vec<u32>> {
        self.checkpoints.take().filter(|_| self.cacheable())
    }

    fn checkpoint(&mut self, tail: &[u8]) -> io::Result<()> {
        let Some(checkpoints) = &mut self.checkpoints else {
            self.scratch = Scratch::HashOnly;
            return Ok(());
        };
        let index = (self.length / COPY_CACHE_MIN - 1) as usize;
        if index >= MAX_CHECKPOINTS {
            self.scratch = Scratch::HashOnly;
            return Ok(());
        }
        let hash: [u8; 32] = self.hash.clone().finalize().into();
        // A short tag predicts a match. Only a full digest of the decoded
        // prefix can justify using those bytes, even if tags collide.
        let tag = u32::from_le_bytes(hash[..4].try_into().unwrap());
        checkpoints.push(tag);
        if let Scratch::Probe(block) = &mut self.scratch {
            if let Some(hint) = self
                .previous
                .iter()
                .find(|hint| hint.checkpoints.get(index) == Some(&tag))
            {
                self.prefix = Some(Prefix {
                    digest: &hint.digest,
                    length: self.length,
                    hash,
                });
                block.clear();
            } else if !self.previous.is_empty() {
                self.resume(tail)?;
            } else {
                // An older destination receipt has no prefix hints.
                self.scratch = Scratch::HashOnly;
            }
        }
        Ok(())
    }

    fn restore_prefix(&self, prefix: &Prefix<'_>, out: &mut Scratch) -> Option<()> {
        let hex = validate_digest(prefix.digest).ok()?;
        let file = File::open(self.target.store.blobs_dir().join(hex)).ok()?;
        let mut writer = crate::tarwrite::HashingWriter::new(out);
        match self.target.compression {
            LayerCompression::Zstd => {
                let mut decoder = zstd::Decoder::new(file).ok()?;
                // Cap decoder memory even for a damaged frame header.
                // Our level-3 layers use a smaller window.
                decoder.window_log_max(23).ok()?;
                io::copy(&mut decoder.take(prefix.length), &mut writer)
            }
            LayerCompression::Gzip => {
                let decoder = flate2::read::GzDecoder::new(file);
                io::copy(&mut decoder.take(prefix.length), &mut writer)
            }
        }
        .ok()?;
        let (_, actual, copied) = writer.finish();
        (copied == prefix.length && actual == prefix.hash).then_some(())
    }

    fn resume(&mut self, tail: &[u8]) -> io::Result<()> {
        let Scratch::Probe(block) = &self.scratch else {
            return Ok(());
        };
        let mut out = self.target.open().map_err(io::Error::other)?;
        if let Some(prefix) = self.prefix.take()
            && self.restore_prefix(&prefix, &mut out).is_none()
        {
            // An evicted or damaged layer is never a source of truth.
            self.scratch = Scratch::HashOnly;
            return Ok(());
        }
        out.write_all(block)?;
        out.write_all(tail)?;
        self.scratch = out;
        Ok(())
    }

    pub(crate) fn materialize(
        mut self,
        diff_id: &str,
        stage: impl FnOnce() -> Result<Self>,
    ) -> Result<CopyData> {
        // An edit in the final partial block or a truncation may only
        // become apparent at the final cache lookup.
        if self.prefix.is_some() {
            self.resume(&[])?;
        }
        if let Some(data) = self.scratch.into_data()? {
            return Ok(data);
        }
        let staged = stage()?;
        if staged.diff_id() != diff_id {
            return Err(BuildError::new("COPY inputs changed while reading"));
        }
        staged
            .scratch
            .into_data()?
            .ok_or_else(|| BuildError::new("missing staged COPY data"))
    }
}

impl Write for CopyWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let probe = matches!(self.scratch, Scratch::Probe(_));
        let track = probe
            || self
                .checkpoints
                .as_ref()
                .is_some_and(|v| v.len() < MAX_CHECKPOINTS);
        let remaining = (COPY_CACHE_MIN - self.length % COPY_CACHE_MIN) as usize;
        let len = if track {
            buf.len().min(remaining)
        } else {
            buf.len()
        };
        // The closing slice is still available when we check this prefix.
        // On a hit we can discard it directly from the source read buffer.
        let complete = probe && len == remaining;
        let n = if complete {
            len
        } else {
            self.scratch.write(&buf[..len])?
        };
        self.hash.update(&buf[..n]);
        self.length += n as u64;
        if track && n == remaining {
            self.checkpoint(if complete { &buf[..n] } else { &[] })?;
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.scratch.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::sha256_hex;
    use tempfile::SpooledData;

    const BLOCK: usize = COPY_CACHE_MIN as usize;

    fn target(store: &Store) -> CopyTarget<'_> {
        CopyTarget {
            store,
            compression: LayerCompression::Zstd,
            staging_dir: None,
        }
    }

    fn emit<'a>(
        target: CopyTarget<'a>,
        previous: &'a [CopyHint],
        bytes: &[u8],
    ) -> Result<CopyWriter<'a>> {
        let mut stream = CopyWriter::new(target, !previous.is_empty(), true, previous)?;
        // Deliberately cross checkpoint boundaries with non-tar-sized writes.
        for part in bytes.chunks(7907) {
            stream.write_all(part)?;
        }
        stream.flush()?;
        assert_eq!(stream.diff_id(), format!("sha256:{}", sha256_hex(bytes)));
        Ok(stream)
    }

    fn publish(store: &Store, mut stream: CopyWriter<'_>) -> Result<CopyHint> {
        let id = stream.diff_id();
        let checkpoints = stream.take_checkpoints().unwrap();
        let CopyData::Compressed(encoder) = stream.materialize(&id, || panic!("second walk"))?
        else {
            panic!("expected a direct layer");
        };
        let layer = store.finish_layer(*encoder, &id)?;
        Ok(CopyHint {
            digest: layer.digest,
            checkpoints,
        })
    }

    #[test]
    fn history_bounds_both_revision_count_and_total_checkpoint_storage() {
        for (size, limit) in [(1, MAX_REVISIONS), (MAX_CHECKPOINTS, 2)] {
            let mut history = Vec::new();
            for n in 0..=MAX_REVISIONS {
                CopyHint {
                    digest: n.to_string(),
                    checkpoints: vec![0; size],
                }
                .remember(&mut history);
            }
            assert_eq!(history.len(), limit);
            assert_eq!(history[0].digest, MAX_REVISIONS.to_string());
        }
    }

    #[test]
    fn hits_including_reverts_keep_only_the_unfinished_block() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::new(dir.path().to_owned())?;
        let a = vec![1; BLOCK * 3 + 11];
        let b = vec![2; a.len()];
        let first = publish(&store, emit(target(&store), &[], &a)?)?;
        let second = publish(
            &store,
            emit(target(&store), std::slice::from_ref(&first), &b)?,
        )?;
        // The probe does not need to read either blob or open a compressor.
        let history = [second, first];
        for hint in &history {
            std::fs::remove_file(store.blob_path(&hint.digest))?;
        }
        for bytes in [&a, &b] {
            let stream = emit(target(&store), &history, bytes)?;
            assert!(matches!(stream.scratch, Scratch::Probe(tail) if tail.len() == 11));
        }
        Ok(())
    }

    #[test]
    fn edits_replay_the_exact_prefix_without_another_walk() -> Result<()> {
        for compression in [LayerCompression::Zstd, LayerCompression::Gzip] {
            replay_edits(compression)?;
        }
        Ok(())
    }

    fn replay_edits(compression: LayerCompression) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::new(dir.path().to_owned())?;
        let direct = CopyTarget {
            compression,
            ..target(&store)
        };
        let original = vec![1; BLOCK * 3 + 11];
        let first = publish(&store, emit(direct, &[], &original)?)?;
        for at in [0, BLOCK - 1, BLOCK, 2 * BLOCK + 7, original.len() - 1] {
            let mut changed = original.clone();
            changed[at] = 2;
            let stream = emit(direct, std::slice::from_ref(&first), &changed)?;
            let edited = publish(&store, stream)?;
            let clean = publish(&store, emit(direct, &[], &changed)?)?;
            assert_eq!(edited.digest, clean.digest);
        }
        let stage = CopyTarget {
            staging_dir: Some(dir.path()),
            ..direct
        };
        // Shorter than the old input, exactly aligned, and a new block.
        for len in [BLOCK - 1, BLOCK, 2 * BLOCK + 11, 4 * BLOCK] {
            let bytes = vec![1; len];
            let stream = emit(stage, std::slice::from_ref(&first), &bytes)?;
            let id = stream.diff_id();
            let data = stream.materialize(&id, || panic!("second walk"))?;
            let CopyData::Tar(SpooledData::InMemory(tar)) = data else {
                panic!("expected a seekable tar");
            };
            assert_eq!(tar.into_inner(), bytes);
        }
        Ok(())
    }

    #[test]
    fn wrong_or_missing_prefix_falls_back_and_rechecks_the_second_walk() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::new(dir.path().to_owned())?;
        let original = vec![1; BLOCK * 2];
        let first = publish(&store, emit(target(&store), &[], &original)?)?;
        let path = store.blob_path(&first.digest);
        // Even valid compressed data cannot substitute for the source prefix.
        let wrong = vec![9; BLOCK * 2];
        std::fs::write(&path, zstd::encode_all(&wrong[..], 3)?)?;
        let mut changed = original.clone();
        changed[BLOCK] = 2;
        for missing in [false, true] {
            if missing {
                std::fs::remove_file(&path)?;
            }
            let stream = emit(target(&store), std::slice::from_ref(&first), &changed)?;
            assert!(matches!(stream.scratch, Scratch::HashOnly));
            let id = stream.diff_id();
            let result = stream.materialize(&id, || emit(target(&store), &[], &wrong));
            assert!(result.is_err_and(|err| err.to_string().contains("inputs changed")));
            let stream = emit(target(&store), std::slice::from_ref(&first), &changed)?;
            let data = stream.materialize(&id, || emit(target(&store), &[], &changed))?;
            assert!(matches!(data, CopyData::Compressed(_)));
        }
        Ok(())
    }

    #[test]
    fn file_and_legacy_probes_retain_tiny_inputs_and_check_the_fallback() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::new(dir.path().to_owned())?;
        for directory in [false, true] {
            let mut stream = CopyWriter::new(target(&store), true, directory, &[])?;
            stream.write_all(&vec![1; BLOCK - 1])?;
            assert!(!stream.cacheable());
            let id = stream.diff_id();
            let data = stream.materialize(&id, || panic!("second walk"))?;
            assert!(matches!(data, CopyData::Tar(SpooledData::InMemory(_))));
            let mut stream = CopyWriter::new(target(&store), true, directory, &[])?;
            stream.write_all(&vec![1; BLOCK])?;
            assert!(stream.cacheable());
            assert!(matches!(stream.scratch, Scratch::HashOnly));
            let id = stream.diff_id();
            let err = stream.materialize(&id, || emit(target(&store), &[], &[2]));
            assert!(err.is_err_and(|err| err.to_string().contains("inputs changed")));
        }
        Ok(())
    }
}
