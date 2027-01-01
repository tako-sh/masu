use std::io::Write;
use std::path::Path;
use std::time::Duration;

use percent_encoding::percent_decode_str;
use reqwest::{Client, StatusCode, Url, redirect};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

use crate::{BuildError, Result, store};

const MAX_DOWNLOAD_BYTES: u64 = 8 * 1024 * 1024 * 1024;

pub(crate) fn is_http(source: &str) -> bool {
    source.split_once("://").is_some_and(|(scheme, _)| {
        scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
    })
}

fn allowed(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
        && url.username().is_empty()
        && url.password().is_none()
}

// Use the requested URL, never a redirect target or Content-Disposition.
// A decoded filename must still be a single ordinary image path component.
fn filename(url: &Url) -> Result<String> {
    let segment = url
        .path_segments()
        .and_then(|mut s| s.next_back())
        .unwrap_or_default();
    let name = percent_decode_str(segment)
        .decode_utf8()
        .map_err(|_| BuildError::new("ADD URL filename is not valid UTF-8"))?;
    if matches!(name.as_ref(), "" | "." | "..")
        || name.starts_with(".wh.")
        || name.contains(['/', '\\'])
        || name.chars().any(char::is_control)
    {
        return Err(BuildError::new(
            "cannot infer a safe filename from ADD URL, specify a file destination",
        ));
    }
    Ok(name.into_owned())
}

fn request_error(error: reqwest::Error) -> BuildError {
    BuildError::new(format!("download ADD source: {}", error.without_url()))
}

/// Stage a remote file with mode 0600 and expose it to the copy path only
/// after the complete response and any requested checksum have been verified.
pub(crate) async fn download(
    source: &str,
    checksum: Option<&str>,
    path: &Path,
    as_dir: bool,
) -> Result<Option<String>> {
    let url = Url::parse(source).map_err(|_| BuildError::new("invalid ADD URL"))?;
    if !allowed(&url) {
        return Err(BuildError::new(
            "ADD requires an HTTP(S) URL without embedded credentials",
        ));
    }
    let name = as_dir.then(|| filename(&url)).transpose()?;
    let expected = checksum
        .map(store::validate_digest)
        .transpose()
        .map_err(|_| BuildError::new("ADD --checksum requires sha256:<64 lowercase hex digits>"))?;

    let client = Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .timeout(Duration::from_secs(1800))
        .user_agent(concat!("roka-builder/", env!("CARGO_PKG_VERSION")))
        .referer(false)
        .redirect(redirect::Policy::custom(|attempt| {
            let next = attempt.url();
            if !allowed(next)
                || (next.scheme() == "http"
                    && attempt
                        .previous()
                        .last()
                        .is_some_and(|u| u.scheme() == "https"))
            {
                return attempt.error("unsafe ADD redirect");
            }
            redirect::Policy::limited(10).redirect(attempt)
        }))
        .build()
        .map_err(request_error)?;
    let mut response = client.get(url).send().await.map_err(request_error)?;
    let status = response.status();
    if !status.is_success() || status == StatusCode::PARTIAL_CONTENT {
        return Err(BuildError::new(format!(
            "ADD download failed with HTTP {status}"
        )));
    }
    if response
        .content_length()
        .is_some_and(|n| n > MAX_DOWNLOAD_BYTES)
    {
        return Err(BuildError::new("ADD download exceeds the size limit"));
    }

    let mut file = NamedTempFile::new_in(path.parent().expect("ADD workspace"))?;
    let mut hasher = expected.map(|_| Sha256::new());
    let mut written = 0u64;
    while let Some(chunk) = response.chunk().await.map_err(request_error)? {
        written += chunk.len() as u64;
        if written > MAX_DOWNLOAD_BYTES {
            return Err(BuildError::new("ADD download exceeds the size limit"));
        }
        if let Some(hasher) = &mut hasher {
            hasher.update(&chunk);
        }
        file.write_all(&chunk)?;
    }
    if let (Some(expected), Some(hasher)) = (expected, hasher)
        && hex::encode(hasher.finalize()) != expected
    {
        return Err(BuildError::new("ADD --checksum mismatch"));
    }
    file.persist_noclobber(path).map_err(|e| e.error)?;
    Ok(name)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    use super::*;

    async fn serve(responses: &'static [&'static str]) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for response in responses {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut lines = BufReader::new(&mut socket).lines();
                while let Some(line) = lines.next_line().await.unwrap() {
                    if line.is_empty() {
                        break;
                    }
                    assert!(!line.to_ascii_lowercase().starts_with("referer:"));
                }
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        format!("http://{address}")
    }

    #[tokio::test]
    async fn verifies_chunked_body_and_preserves_requested_filename_across_redirect() -> Result<()>
    {
        let host = serve(&[
            "HTTP/1.1 302 Found\r\nLocation: /actual\r\nConnection: close\r\n\r\n",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nhe\r\n3\r\nllo\r\n0\r\n\r\n",
        ])
        .await;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("download");
        let checksum = format!("sha256:{}", store::sha256_hex(b"hello"));
        let source = format!("{host}/hello%20world+1?token=private");
        let name = download(&source, Some(&checksum), &path, true).await?;
        assert_eq!(name.as_deref(), Some("hello world+1"));
        assert_eq!(fs::read(&path)?, b"hello");
        assert_eq!(fs::metadata(path)?.permissions().mode() & 0o777, 0o600);
        Ok(())
    }

    #[tokio::test]
    async fn failed_downloads_leave_no_file_and_redact_urls() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("download");
        let host = serve(&[
            "HTTP/1.1 404 Not Found\r\nConnection: close\r\n\r\n",
            "HTTP/1.1 302 Found\r\nLocation: file:///private\r\nConnection: close\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 8589934593\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nshort",
            "HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nwrong",
        ])
        .await;
        let source = format!("{host}/?token=private");
        let checksum = format!("sha256:{}", store::sha256_hex(b"hello"));
        for message in ["404", "download", "size limit", "download", "mismatch"] {
            let err = download(&source, Some(&checksum), &path, false)
                .await
                .unwrap_err();
            assert!(err.to_string().contains(message), "{err}");
            assert!(!err.to_string().contains("private"));
            assert_eq!(fs::read_dir(dir.path())?.count(), 0);
        }
        Ok(())
    }

    #[tokio::test]
    async fn rejects_invalid_inputs_before_request() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("download");
        let host = "http://127.0.0.1";
        for segment in ["", "dir/", "a%2Fb", "%00x", "%FF", ".wh.name", "%2e%2e"] {
            let url = format!("{host}/{segment}");
            let err = download(&url, None, &path, true).await.unwrap_err();
            assert!(err.to_string().contains("filename"), "{segment}: {err}");
        }
        for url in ["file:///private", "http://user:private@127.0.0.1/file"] {
            let err = download(url, None, &path, false).await.unwrap_err();
            assert!(err.to_string().contains("HTTP(S)"), "{err}");
            assert!(!err.to_string().contains("private"));
        }
        let err = download(host, Some("sha256:bad"), &path, false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("ADD --checksum"), "{err}");
        Ok(())
    }
}
