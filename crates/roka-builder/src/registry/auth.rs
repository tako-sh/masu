//! Docker configuration and the HTTP challenge flow for pulls and pushes.
use std::collections::HashMap;
use std::fs;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use reqwest::header::{HeaderMap, WWW_AUTHENTICATE};
use reqwest::{Method, Response, StatusCode, Url};
use serde_json::Value;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::Mutex as AsyncMutex;

use super::{RegistryClient, RequestBody, bounded_body};
use crate::{BuildError, ImageRef, Result};

#[derive(Default)]
pub(super) struct Credentials {
    auths: HashMap<String, (String, String)>,
    cred_helpers: HashMap<String, String>,
    creds_store: Option<String>,
}

impl Credentials {
    pub(super) fn load() -> Self {
        std::env::var_os("DOCKER_CONFIG")
            .filter(|v| !v.is_empty())
            .map(|dir| std::path::PathBuf::from(dir).join("config.json"))
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|v| !v.is_empty())
                    .map(|home| std::path::PathBuf::from(home).join(".docker/config.json"))
            })
            .and_then(|path| fs::read(path).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .map(|config| Self::from_config(&config))
            .unwrap_or_default()
    }

    pub(super) fn from_config(value: &Value) -> Self {
        let mut creds = Self::default();
        if let Some(entries) = value.get("auths").and_then(Value::as_object) {
            for (key, entry) in entries {
                let Some(auth) = entry.get("auth").and_then(Value::as_str) else {
                    continue;
                };
                let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(auth) else {
                    continue;
                };
                let Ok(text) = String::from_utf8(decoded) else {
                    continue;
                };
                if let Some((user, pass)) = text.split_once(':') {
                    creds.auths.insert(
                        normalize_auth_key(key),
                        (user.to_string(), pass.to_string()),
                    );
                }
            }
        }
        if let Some(helpers) = value.get("credHelpers").and_then(Value::as_object) {
            for (key, helper) in helpers {
                if let Some(helper) = helper.as_str().filter(|s| !s.is_empty()) {
                    creds
                        .cred_helpers
                        .insert(normalize_auth_key(key), helper.to_string());
                }
            }
        }
        creds.creds_store = value
            .get("credsStore")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        creds
    }

    async fn lookup(&self, reference: &ImageRef) -> Option<(String, String)> {
        let key = normalize_auth_key(&reference.registry);
        // Docker uses a historical URL for the Hub in native credential stores.
        let server = if key == "docker.io" {
            "https://index.docker.io/v1/"
        } else {
            &key
        };
        // A registry-specific helper can refresh short-lived cloud credentials.
        // Give it priority over a stale inline login for the same registry.
        if let Some(helper) = self.cred_helpers.get(&key).or(self.creds_store.as_ref())
            && let Some(pair) =
                tokio::time::timeout(Duration::from_secs(30), credential_helper(helper, server))
                    .await
                    .ok()
                    .flatten()
        {
            return Some(pair);
        }
        self.auths.get(&key).cloned()
    }
}

fn normalize_auth_key(key: &str) -> String {
    let key = key.trim().trim_end_matches('/');
    let host = key
        .strip_prefix("https://")
        .or_else(|| key.strip_prefix("http://"))
        .unwrap_or(key);
    let host = host.strip_suffix("/v1").unwrap_or(host);
    match host {
        "index.docker.io" | "registry-1.docker.io" => "docker.io".to_string(),
        _ => host.to_string(),
    }
}

async fn credential_helper(helper: &str, server: &str) -> Option<(String, String)> {
    let mut child = Command::new(format!("docker-credential-{helper}"))
        .arg("get")
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    child
        .stdin
        .take()?
        .write_all(server.as_bytes())
        .await
        .ok()?;
    let output = child.wait_with_output().await.ok()?;
    if !output.status.success() {
        return None;
    }
    let value: Value = serde_json::from_slice(&output.stdout).ok()?;
    let username = value.get("Username")?.as_str()?.to_string();
    let secret = value.get("Secret")?.as_str()?.to_string();
    Some((username, secret))
}

enum Authorization {
    Basic(String, String),
    Bearer(String),
}

// Scope includes the source repository for mounts. Only refreshes serialize,
// never the actual layer transfers or requests to other repositories.
type Session = Arc<AsyncMutex<Option<Arc<Authorization>>>>;

#[derive(Default)]
pub(super) struct AuthCache(Mutex<HashMap<(String, String), Session>>);

impl AuthCache {
    fn session(&self, reference: &ImageRef, scope: &str) -> Session {
        self.0
            .lock()
            .unwrap()
            .entry((reference.api_endpoint().to_owned(), scope.to_owned()))
            .or_default()
            .clone()
    }
}

impl RegistryClient {
    pub(super) async fn request(
        &self,
        reference: &ImageRef,
        method: Method,
        url: &str,
        headers: &[(&str, &str)],
        body: &RequestBody,
        scope: &str,
    ) -> Result<Response> {
        let url = Url::parse(url).map_err(|_| BuildError::new("invalid registry request URL"))?;
        let session = self.auth.session(reference, scope);
        let mut auth = session.lock().await.clone();
        let mut refreshed = false;
        let mut retried = false;
        let mut waited_dns = false;
        loop {
            let mut request = self.client.request(method.clone(), url.clone());
            for (name, value) in headers {
                request = request.header(*name, *value);
            }
            if method == Method::POST && matches!(body, RequestBody::Empty) {
                request = request.header(reqwest::header::CONTENT_LENGTH, 0);
            }
            request = match auth.as_deref() {
                Some(Authorization::Basic(user, password)) => {
                    request.basic_auth(user, Some(password))
                }
                Some(Authorization::Bearer(token)) => request.bearer_auth(token),
                None => request,
            };
            let response = match body.apply(request).await?.send().await {
                Ok(response) => response,
                Err(error) => {
                    let reason = request_failure(error);
                    if reason == "DNS lookup failed" && !waited_dns && roka_dns::enabled() {
                        waited_dns = true;
                        if let Some(host) = url.host_str()
                            && let Err(error) = roka_dns::wait_for_host(host).await
                        {
                            return Err(BuildError::new(format!(
                                "registry {method} request failed: {error}"
                            )));
                        }
                        if url.host_str().is_some() {
                            continue;
                        }
                    }
                    return Err(BuildError::new(format!(
                        "registry {method} request failed: {reason}"
                    )));
                }
            };
            if !retried
                && matches!(method, Method::GET | Method::HEAD)
                && let Some(delay) = retry_delay(response.status(), response.headers())
            {
                drop(response);
                tokio::time::sleep(delay).await;
                retried = true;
                continue;
            }
            if response.status() != StatusCode::UNAUTHORIZED {
                return Ok(response);
            }
            let denied =
                || BuildError::new(format!("registry authentication required for {reference}"));
            if refreshed || response.url().origin() != url.origin() {
                return Err(denied());
            }
            let mut current = session.lock().await;
            // A concurrent request may already have replaced the rejected
            // credentials. Retry once with the new value in either case.
            if current
                .as_ref()
                .is_none_or(|now| auth.as_ref().is_some_and(|old| Arc::ptr_eq(now, old)))
            {
                let next = self
                    .authorize(reference, &method, response.headers(), scope)
                    .await?;
                *current = Some(Arc::new(next));
            }
            auth = current.clone();
            refreshed = true;
        }
    }

    async fn authorize(
        &self,
        reference: &ImageRef,
        method: &Method,
        headers: &HeaderMap,
        scope: &str,
    ) -> Result<Authorization> {
        let denied =
            || BuildError::new(format!("registry authentication required for {reference}"));
        match challenge(headers).ok_or_else(denied)? {
            Challenge::Basic => {
                let (user, password) = self
                    .credentials
                    .lookup(reference)
                    .await
                    .ok_or_else(denied)?;
                Ok(Authorization::Basic(user, password))
            }
            Challenge::Bearer(header) => {
                let params = parse_challenge(header);
                // A HEAD challenge may only mention pull, even when the next
                // request needs push or a mount needs two repositories.
                let requested = if method == Method::GET {
                    params
                        .get("scope")
                        .map(String::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(scope)
                } else {
                    scope
                };
                let token_url = token_url(&params, requested)?;
                Ok(Authorization::Bearer(
                    self.fetch_token(reference, token_url).await?,
                ))
            }
        }
    }

    async fn fetch_token(&self, reference: &ImageRef, url: Url) -> Result<String> {
        let credentials = self.credentials.lookup(reference).await;
        let mut waited_dns = false;
        let response = loop {
            let mut request = self.client.get(url.clone());
            if let Some((user, pass)) = &credentials {
                request = request.basic_auth(user, Some(pass));
            }
            match request.send().await {
                Ok(response) => break response,
                Err(error) => {
                    let reason = request_failure(error);
                    if reason == "DNS lookup failed" && !waited_dns && roka_dns::enabled() {
                        waited_dns = true;
                        if let Some(host) = url.host_str()
                            && let Err(error) = roka_dns::wait_for_host(host).await
                        {
                            return Err(BuildError::new(format!(
                                "registry token request failed: {error}"
                            )));
                        }
                        if url.host_str().is_some() {
                            continue;
                        }
                    }
                    return Err(BuildError::new(format!(
                        "registry token request failed: {reason}"
                    )));
                }
            }
        };
        if response.status() != StatusCode::OK {
            return Err(BuildError::new(format!(
                "registry authorization failed with HTTP {}",
                response.status()
            )));
        }
        let bytes = bounded_body(response, 1024 * 1024).await?;
        let value: Value = serde_json::from_slice(&bytes)
            .map_err(|e| BuildError::new(format!("invalid registry token response: {e}")))?;
        ["token", "access_token"]
            .into_iter()
            .filter_map(|key| value.get(key)?.as_str())
            .find(|token| !token.is_empty())
            .map(str::to_string)
            .ok_or_else(|| BuildError::new("registry token response has no token"))
    }
}

// Only return fixed categories. Redirects and token requests can contain
// signed URLs, and the error chain may include server-controlled text.
pub(super) fn request_failure(error: reqwest::Error) -> &'static str {
    use std::error::Error;
    use std::io::ErrorKind;

    if error.is_timeout() {
        return "network timeout";
    }
    if error.is_redirect() {
        return "registry redirect failed";
    }
    let mut cause = error.source();
    while let Some(err) = cause {
        if err.to_string() == "dns error" {
            return "DNS lookup failed";
        }
        if let Some(io) = err.downcast_ref::<std::io::Error>() {
            // hyper-rustls wraps the handshake I/O error in io::Error::other.
            let io = io
                .get_ref()
                .and_then(|inner| inner.downcast_ref::<std::io::Error>())
                .unwrap_or(io);
            match io.kind() {
                ErrorKind::ConnectionRefused => return "connection refused",
                ErrorKind::ConnectionReset => return "connection reset",
                ErrorKind::NetworkUnreachable | ErrorKind::HostUnreachable => {
                    return "network unreachable";
                }
                ErrorKind::InvalidData if error.is_connect() => {
                    return "TLS handshake failed (check certificate trust and system time)";
                }
                _ => {}
            }
        }
        cause = err.source();
    }
    if error.is_connect() {
        "could not connect to registry"
    } else {
        "error sending request"
    }
}

fn token_url(params: &HashMap<String, String>, scope: &str) -> Result<Url> {
    let realm = params
        .get("realm")
        .ok_or("registry did not provide a bearer realm")?;
    let mut url = Url::parse(realm).map_err(|_| BuildError::new("invalid registry token realm"))?;
    if url.scheme() != "https" {
        return Err(BuildError::new("registry token endpoint must use HTTPS"));
    }
    if let Some(service) = params.get("service").filter(|s| !s.is_empty()) {
        url.query_pairs_mut().append_pair("service", service);
    }
    for item in scope.split_ascii_whitespace() {
        url.query_pairs_mut().append_pair("scope", item);
    }
    Ok(url)
}

fn retry_delay(status: StatusCode, headers: &HeaderMap) -> Option<Duration> {
    if !matches!(
        status,
        StatusCode::TOO_MANY_REQUESTS
            | StatusCode::BAD_GATEWAY
            | StatusCode::SERVICE_UNAVAILABLE
            | StatusCode::GATEWAY_TIMEOUT
    ) {
        return None;
    }
    match headers.get(reqwest::header::RETRY_AFTER) {
        Some(value) => {
            let seconds = value.to_str().ok()?.parse::<u64>().ok()?;
            (seconds <= 5).then_some(Duration::from_secs(seconds))
        }
        None if status == StatusCode::TOO_MANY_REQUESTS => None,
        None => Some(Duration::from_millis(250)),
    }
}

#[derive(Debug, PartialEq)]
enum Challenge<'a> {
    Basic,
    Bearer(&'a str),
}

fn challenge(headers: &HeaderMap) -> Option<Challenge<'_>> {
    let mut basic = None;
    for header in headers
        .get_all(WWW_AUTHENTICATE)
        .iter()
        .filter_map(|h| h.to_str().ok())
    {
        let header = header.trim();
        let scheme = header.split_ascii_whitespace().next().unwrap_or_default();
        if scheme.eq_ignore_ascii_case("bearer") {
            return Some(Challenge::Bearer(header));
        }
        if scheme.eq_ignore_ascii_case("basic") {
            basic = Some(Challenge::Basic);
        }
    }
    basic
}

fn parse_challenge(header: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let rest = header
        .split_once(char::is_whitespace)
        .map(|(_, rest)| rest)
        .unwrap_or(header);
    let bytes = rest.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b',') {
            i += 1;
        }
        let key_start = i;
        while i < bytes.len()
            && bytes[i] != b'='
            && bytes[i] != b','
            && !bytes[i].is_ascii_whitespace()
        {
            i += 1;
        }
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            break;
        }
        let key = rest[key_start..i].trim().to_ascii_lowercase();
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b'"' {
            i += 1;
            let value_start = i;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'"' {
                    break;
                }
                i += 1;
            }
            let value = rest[value_start..i.min(rest.len())].replace("\\\"", "\"");
            map.insert(key, value);
            if i < bytes.len() {
                i += 1;
            }
        } else {
            let value_start = i;
            while i < bytes.len() && bytes[i] != b',' {
                i += 1;
            }
            map.insert(key, rest[value_start..i].trim().to_string());
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn connection_failures_identify_the_cause_without_exposing_the_url() {
        struct Offline;
        impl reqwest::dns::Resolve for Offline {
            fn resolve(&self, _: reqwest::dns::Name) -> reqwest::dns::Resolving {
                Box::pin(async { Err("private resolver text".into()) })
            }
        }
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();
        let client = reqwest::Client::builder()
            .no_proxy()
            .dns_resolver(Arc::new(Offline))
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let dns = client
            .get("https://registry.invalid/?token=secret")
            .send()
            .await
            .unwrap_err();
        assert_eq!(request_failure(dns), "DNS lookup failed");
        let url = format!("https://{addr}/private?token=secret");
        let send = client.get(&url).send();
        let invalid_tls = async {
            let (mut socket, _) = server.accept().await.unwrap();
            let mut hello = [0; 4096];
            tokio::io::AsyncReadExt::read(&mut socket, &mut hello)
                .await
                .unwrap();
            socket.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
        };
        let (result, ()) = tokio::join!(send, invalid_tls);
        let reason = request_failure(result.unwrap_err());
        assert!(reason.starts_with("TLS handshake failed"), "{reason}");
        assert!(!reason.contains("secret"));

        drop(server);
        let refused = client.get(url).send().await.unwrap_err();
        assert_eq!(request_failure(refused), "connection refused");
    }

    #[test]
    fn parses_bearer_challenges_with_quoted_values() {
        let params = parse_challenge(
            r#"Bearer realm="https://auth.docker.io/token",service="registry.docker.io",scope="repository:library/alpine:pull""#,
        );
        assert_eq!(params["realm"], "https://auth.docker.io/token");
        assert_eq!(params["service"], "registry.docker.io");
        assert_eq!(params["scope"], "repository:library/alpine:pull");
    }

    #[test]
    fn normalizes_auth_keys() {
        assert_eq!(
            normalize_auth_key("https://index.docker.io/v1/"),
            "docker.io"
        );
        assert_eq!(normalize_auth_key("ghcr.io/"), "ghcr.io");
        assert_eq!(normalize_auth_key("registry-1.docker.io"), "docker.io");
    }

    #[test]
    fn bearer_challenge_keeps_both_mount_scopes_and_existing_query() {
        let mut headers = HeaderMap::new();
        headers.append(WWW_AUTHENTICATE, "Basic realm=\"test\"".parse().unwrap());
        let bearer = r#"bEaReR realm = "https://ghcr.io/token?client=test", service="ghcr.io", scope="repository:org/app:pull""#;
        headers.append(WWW_AUTHENTICATE, bearer.parse().unwrap());
        assert_eq!(challenge(&headers), Some(Challenge::Bearer(bearer)));
        let params = parse_challenge(bearer);
        let url = token_url(
            &params,
            "repository:org/app:pull,push repository:org/base:pull",
        )
        .unwrap();
        assert_eq!(
            url.query_pairs().collect::<Vec<_>>(),
            [
                ("client".into(), "test".into()),
                ("service".into(), "ghcr.io".into()),
                ("scope".into(), "repository:org/app:pull,push".into()),
                ("scope".into(), "repository:org/base:pull".into()),
            ]
        );
        let params = parse_challenge(r#"Bearer realm="http://example.org/token""#);
        assert!(token_url(&params, "test").is_err());
    }

    #[test]
    fn respects_registry_backoff_limits() {
        let mut headers = HeaderMap::new();
        assert_eq!(retry_delay(StatusCode::TOO_MANY_REQUESTS, &headers), None);
        for (value, seconds) in [("2", Some(2)), ("3600", None), ("bad", None)] {
            headers.insert(reqwest::header::RETRY_AFTER, value.parse().unwrap());
            assert_eq!(
                retry_delay(StatusCode::TOO_MANY_REQUESTS, &headers),
                seconds.map(Duration::from_secs)
            );
        }
    }
}
