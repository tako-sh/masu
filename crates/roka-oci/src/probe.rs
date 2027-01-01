//! Bounded HTTP/1 probes. Inputs live for one request and never enter task
//! configuration, inspection output, events, or diagnostic messages.
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, net::Ipv4Addr, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};

const LIMIT: usize = 8192;

#[derive(Clone, Copy, Serialize, Deserialize)]
pub enum Method {
    Head,
    Get,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub enum StatusPolicy {
    AnyFinal,
    Success,
    SuccessOrRedirect,
}

/// An HTTP readiness request. Any final response counts by default, including
/// 404 and 405. Optionally require 2xx and an exact echoed request header.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpProbe {
    pub method: Method,
    pub host: String,
    pub path: String,
    pub headers: BTreeMap<String, String>,
    pub status: StatusPolicy,
    pub echo_header: Option<String>,
}

impl Default for HttpProbe {
    fn default() -> Self {
        Self {
            method: Method::Head,
            host: "localhost".into(),
            path: "/".into(),
            headers: BTreeMap::new(),
            status: StatusPolicy::AnyFinal,
            echo_header: None,
        }
    }
}

impl HttpProbe {
    /// For applications using local port forwarding with a different engine.
    pub async fn check_loopback(&self, port: u16) -> Result<bool, String> {
        self.check(Ipv4Addr::LOCALHOST, port).await
    }

    fn request(&self) -> Result<String, String> {
        use std::fmt::Write;
        let method = match self.method {
            Method::Head => "HEAD",
            Method::Get => "GET",
        };
        if self.host.is_empty()
            || !self.host.bytes().all(|b| b.is_ascii_graphic())
            || !self.path.starts_with('/')
            || !self.path.bytes().all(|b| b.is_ascii_graphic())
            || self.host.len() + self.path.len() > LIMIT
            || self.headers.len() > 64
        {
            return Err("invalid HTTP probe target".into());
        }
        let mut request = format!(
            "{method} {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n",
            self.path, self.host
        );
        let mut names = std::collections::BTreeSet::new();
        for (key, value) in &self.headers {
            if key.is_empty()
                || key.len() + value.len() > LIMIT
                || !key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
                || !value.bytes().all(|b| b.is_ascii_graphic() || b == b' ')
                || matches!(
                    key.to_ascii_lowercase().as_str(),
                    "host"
                        | "connection"
                        | "content-length"
                        | "transfer-encoding"
                        | "upgrade"
                        | "expect"
                )
                || !names.insert(key.to_ascii_lowercase())
            {
                return Err("invalid HTTP probe header".into());
            }
            write!(request, "{key}: {value}\r\n").unwrap();
            if request.len() > LIMIT {
                return Err("HTTP probe too large".into());
            }
        }
        if let Some(key) = &self.echo_header
            && self.headers.get(key).is_none_or(|v| v.trim().is_empty())
        {
            return Err("missing HTTP probe echo header".into());
        }
        request.push_str("\r\n");
        if request.len() > LIMIT {
            return Err("HTTP probe too large".into());
        }
        Ok(request)
    }

    pub(crate) async fn check(&self, ip: Ipv4Addr, port: u16) -> Result<bool, String> {
        let request = self.request()?;
        let exchange = async {
            let mut stream = TcpStream::connect((ip, port)).await?;
            stream.write_all(request.as_bytes()).await?;
            let mut bytes = [0; LIMIT];
            let mut count = 0;
            while count < LIMIT {
                let n = stream.read(&mut bytes[count..]).await?;
                if n == 0 {
                    break;
                }
                count += n;
                let mut fields = [httparse::EMPTY_HEADER; 64];
                let mut response = httparse::Response::new(&mut fields);
                match response.parse(&bytes[..count]) {
                    Ok(httparse::Status::Partial) => continue,
                    Ok(httparse::Status::Complete(_)) => {}
                    Err(_) => break,
                }
                let code = response.code.unwrap_or_default();
                let end = match self.status {
                    StatusPolicy::AnyFinal => 600,
                    StatusPolicy::Success => 300,
                    StatusPolicy::SuccessOrRedirect => 400,
                };
                if !(200..end).contains(&code) {
                    break;
                }
                if let Some(key) = &self.echo_header {
                    let mut echoes = response
                        .headers
                        .iter()
                        .filter(|h| h.name.eq_ignore_ascii_case(key));
                    if echoes.next().map(|h| h.value) != Some(self.headers[key].as_bytes())
                        || echoes.next().is_some()
                    {
                        break;
                    }
                }
                return Ok::<_, std::io::Error>(true);
            }
            Ok(false)
        };
        Ok(matches!(
            tokio::time::timeout(Duration::from_secs(2), exchange).await,
            Ok(Ok(true))
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    async fn responds(probe: &HttpProbe, response: &str) -> bool {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let serve = async {
            let (mut connection, _) = listener.accept().await.unwrap();
            let expected = probe.request().unwrap();
            let mut bytes = vec![0; expected.len()];
            connection.read_exact(&mut bytes).await.unwrap();
            assert_eq!(bytes, expected.as_bytes());
            connection.write_all(response.as_bytes()).await.unwrap();
        };
        let (result, ()) = tokio::join!(probe.check_loopback(port), serve);
        result.unwrap()
    }

    #[tokio::test]
    async fn response_policies_require_complete_http() {
        let mut probe = HttpProbe::default();
        assert!(responds(&probe, "HTTP/1.1 405 Method Not Allowed\r\n\r\n").await);
        assert!(!responds(&probe, "HTTP/1.1 200 OK\r\n").await);
        assert!(!responds(&probe, "garbage\r\n\r\n").await);
        probe.status = StatusPolicy::SuccessOrRedirect;
        assert!(responds(&probe, "HTTP/1.0 302 Found\r\n\r\n").await);
        assert!(!responds(&probe, "HTTP/1.1 503 Unavailable\r\n\r\n").await);
        let long = "x".repeat(LIMIT);
        assert!(!responds(&probe, &format!("HTTP/1.1 200 OK\r\nFoo: {long}\r\n\r\n")).await);
    }

    #[tokio::test]
    async fn requires_one_exact_echo_and_an_allowed_status() {
        let probe = HttpProbe {
            method: Method::Get,
            path: "/check".into(),
            headers: BTreeMap::from([("X-Check".into(), "nonce".into())]),
            status: StatusPolicy::Success,
            echo_header: Some("X-Check".into()),
            ..Default::default()
        };
        assert!(responds(&probe, "HTTP/1.1 200 OK\r\nx-check: nonce\r\n\r\n").await);
        for reply in [
            "HTTP/1.1 200 OK\r\n\r\n",
            "HTTP/1.1 200 OK\r\nX-Check: other\r\n\r\n",
            "HTTP/1.1 200 OK\r\nX-Check: nonce\r\nx-check: nonce\r\n\r\n",
            "HTTP/1.1 301 Moved\r\nX-Check: nonce\r\n\r\n",
        ] {
            assert!(!responds(&probe, reply).await);
        }
    }

    #[test]
    fn rejects_invalid_inputs_without_disclosing_headers() {
        for (key, value) in [
            ("HOsT", "private"),
            ("Content-Length", "1"),
            ("X-Check", "private\r\nInjected: yes"),
        ] {
            let probe = HttpProbe {
                headers: BTreeMap::from([(key.into(), value.into())]),
                ..Default::default()
            };
            assert_eq!(probe.request().unwrap_err(), "invalid HTTP probe header");
        }
        let probe = HttpProbe {
            path: "/\r\nHost: wrong".into(),
            ..Default::default()
        };
        assert!(probe.request().is_err());
    }
}
