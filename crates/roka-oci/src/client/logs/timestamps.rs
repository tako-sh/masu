//! Each 16-byte index entry records a raw stream offset and UTC nanoseconds.
//! One record covers a whole drain batch, independent of line count.
use super::{open, read};
use std::{
    collections::VecDeque,
    fs::File,
    io::{Error, Result},
    path::Path,
    time::SystemTime,
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

#[derive(Debug, Default, Clone, Copy)]
pub struct LogOptions {
    pub tail: Option<usize>,
    /// Include lines whose first bytes arrived at or after this instant.
    pub since: Option<SystemTime>,
    pub timestamps: bool,
}

/// Parse a relative Go duration or an RFC3339 timestamp once, before following.
pub fn parse_since(input: &str) -> std::result::Result<SystemTime, String> {
    if let Some(age) = crate::service::parse_duration(input) {
        return SystemTime::now()
            .checked_sub(age)
            .ok_or("duration out of range".into());
    }
    OffsetDateTime::parse(input, &Rfc3339)
        .map(Into::into)
        .map_err(|_| "expected a duration like 10m or RFC3339 timestamp".into())
}

pub(super) struct Reader {
    index: Option<File>,
    offset: u64,
    times: VecDeque<(u64, i64)>,
    options: LogOptions,
    start: bool,
    include: bool,
}

impl Reader {
    pub(super) fn new(path: &Path, options: LogOptions) -> Result<Option<Self>> {
        if !options.timestamps && options.since.is_none() {
            return Ok(None);
        }
        let index = match open(&path.with_extension("times"), false) {
            Ok(file) => Some(file),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        Ok(Some(Self {
            index,
            offset: 0,
            times: VecDeque::new(),
            options,
            start: true,
            include: false,
        }))
    }

    pub(super) fn refresh(&mut self) -> Result<()> {
        let Some(index) = &self.index else {
            return Ok(());
        };
        let (data, offset, _) = read(index, Some(self.offset), u64::MAX)?;
        if offset - self.offset != data.len() as u64 {
            self.times.clear();
        }
        self.offset = offset;
        for record in data.as_chunks::<16>().0 {
            let start = u64::from_le_bytes(record[..8].try_into().unwrap());
            let nanos = i64::from_le_bytes(record[8..].try_into().unwrap());
            self.times.push_back((start, nanos));
            if self.times.len() > super::BATCH as usize / 16 {
                self.times.pop_front();
            }
        }
        Ok(())
    }

    pub(super) fn render(&mut self, data: &[u8], end: u64, previous: u64) -> Result<Vec<u8>> {
        let mut position = end - data.len() as u64;
        if position != previous {
            self.start = true;
        }
        let mut out = Vec::new();
        let mut cached = None;
        for part in data.split_inclusive(|c| *c == b'\n') {
            if self.start {
                while self.times.get(1).is_some_and(|(at, _)| *at <= position) {
                    self.times.pop_front();
                    cached = None;
                }
                let stamp = self
                    .times
                    .front()
                    .filter(|(at, _)| *at <= position)
                    .map(|(_, ns)| *ns);
                self.include = self.options.since.is_none_or(|since| {
                    stamp.is_some_and(|ns| {
                        ns as i128 >= OffsetDateTime::from(since).unix_timestamp_nanos()
                    })
                });
                if self.include && self.options.timestamps {
                    if cached.is_none() {
                        cached = Some(match stamp {
                            Some(ns) => OffsetDateTime::from_unix_timestamp_nanos(ns.into())
                                .map_err(Error::other)?
                                .format(&Rfc3339)
                                .map_err(Error::other)?,
                            None => "unknown".into(),
                        });
                    }
                    out.extend_from_slice(cached.as_ref().unwrap().as_bytes());
                    out.push(b' ');
                }
            }
            if self.include {
                out.extend_from_slice(part);
            }
            position += part.len() as u64;
            self.start = part.ends_with(b"\n");
        }
        Ok(out)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::super::{append_at, copy_options, create};
    use super::*;
    #[tokio::test]
    async fn since_tracks_first_byte_of_a_line_across_writes_and_reopen() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("stdout.log");
        let log = create(&path, 64).unwrap();
        append_at(&log, b"skip\npart", 1_000_000_000).unwrap();
        drop(log);
        let log = create(&path, 64).unwrap();
        append_at(&log, b"ial\nkeep\nlast", 2_000_000_000).unwrap();
        let (_, done) = tokio::sync::watch::channel(true);
        let mut out = vec![];
        let options = LogOptions {
            tail: Some(3),
            since: Some(parse_since("1970-01-01T00:00:02Z").unwrap()),
            timestamps: true,
        };
        copy_options(&path, &mut out, done, options).await.unwrap();
        assert_eq!(out, b"1970-01-01T00:00:02Z keep\n1970-01-01T00:00:02Z last");
        assert!(parse_since("10m").is_ok());
        assert!(parse_since("-2s").is_err());
    }
}
