//! Publish only complete archives. A lost connection must leave no partial target.
use crate::Result;
use std::path::{Path, PathBuf};
use tokio::io::AsyncWriteExt;

pub(crate) struct Output {
    pub(crate) writer: tokio::fs::File,
    temp: tempfile::TempPath,
    target: PathBuf,
}

impl Output {
    pub(crate) fn new(target: PathBuf) -> Result<Self> {
        let parent = target.parent().unwrap_or(Path::new("."));
        let (file, temp) = tempfile::NamedTempFile::new_in(parent)?.into_parts();
        Ok(Self {
            writer: tokio::fs::File::from_std(file),
            temp,
            target,
        })
    }
    pub(crate) async fn commit(mut self) -> Result<()> {
        self.writer.flush().await?;
        self.writer.sync_all().await?;
        self.temp.persist_noclobber(&self.target)?;
        Ok(())
    }
}
