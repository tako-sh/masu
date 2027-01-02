//! Resolve mutable names once, then copy an immutable manifest with skopeo.
//! Never echo source URLs, credentials or registry responses into logs.
use super::parse_id;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs,
    io::{self, Read},
    path::Path,
    process::Stdio,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};
use tokio::{process::Command, time::timeout};

fn reference(source: &str) -> Result<(&str, Option<&str>), String> {
    let name = source.strip_prefix("docker://").unwrap_or(source);
    if name.is_empty()
        || name.len() > 1024
        || name.starts_with(['-', '.', '/'])
        || name.contains("://")
        || !name
            .bytes()
            .all(|v| v.is_ascii_alphanumeric() || b"./_:@-[]".contains(&v))
    {
        return Err("invalid image registry reference".into());
    }
    let Some((path, digest)) = name.split_once('@') else {
        return Ok((name, None));
    };
    if path.is_empty() || !digest.starts_with("sha256:") || parse_id(digest).is_err() {
        return Err("invalid registry manifest digest".into());
    }
    Ok((path, Some(digest)))
}

fn pinned(name: &str, pin: &str) -> String {
    // A port in a registry authority is not an image tag.
    let repo = match name.rsplit_once(':') {
        Some((repo, tag)) if !tag.contains('/') => repo,
        _ => name,
    };
    format!("docker://{repo}@{pin}")
}

fn registry_host(name: &str) -> &str {
    let first = name.split('/').next().unwrap_or(name);
    let host = if name.contains('/')
        && (first == "localhost" || first.contains('.') || first.contains(':'))
    {
        first
    } else {
        return "registry-1.docker.io";
    };
    let host = match host.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') && port.bytes().all(|b| b.is_ascii_digit()) => {
            host
        }
        _ => host,
    };
    match host {
        "docker.io" | "index.docker.io" | "registry-1.docker.io" => "registry-1.docker.io",
        _ => host,
    }
}

async fn wait_registry_host(name: &str) -> Result<(), String> {
    roka_dns::wait_for_host(registry_host(name))
        .await
        .map_err(|error| error.to_string())
}

const SKOPEO: &str = "/usr/bin/skopeo";

/// Registry units execute a fixed binary independently of the caller's PATH.
pub fn checked_skopeo() -> Result<&'static str, String> {
    require_skopeo(Path::new(SKOPEO))?;
    Ok(SKOPEO)
}

fn require_skopeo(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    if !path
        .metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    {
        return Err(
            "Registry transfers require /usr/bin/skopeo. Install skopeo on the server.".into(),
        );
    }
    Ok(())
}

fn unit_name() -> String {
    let mut bytes = [0u8; 8];
    let random = fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .is_ok();
    if !random {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos() as u64);
        bytes = (std::process::id() as u64 ^ nanos).to_le_bytes();
    }
    format!("roka-skopeo-{}.service", hex::encode(bytes))
}

struct SkopeoUnit {
    name: String,
    done: bool,
}

impl SkopeoUnit {
    fn new() -> Self {
        Self {
            name: unit_name(),
            done: false,
        }
    }

    fn disarm(&mut self) {
        self.done = true;
    }

    async fn cleanup(&mut self) {
        if self.done {
            return;
        }
        self.done = true;
        let commands: [&[&str]; 2] = [
            &[
                "--user",
                "kill",
                "--kill-whom=all",
                "--signal=KILL",
                self.name.as_str(),
            ],
            &["--user", "stop", self.name.as_str()],
        ];
        for args in commands {
            let _ = timeout(
                Duration::from_secs(5),
                Command::new("systemctl")
                    .args(args.iter().copied())
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status(),
            )
            .await;
        }
    }
}

impl Drop for SkopeoUnit {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        self.done = true;
        let name = self.name.clone();
        let spawned = std::thread::Builder::new()
            .name("roka-skopeo-cleanup".into())
            .spawn(move || {
                let commands: [&[&str]; 2] = [
                    &["--user", "kill", "--kill-whom=all", "--signal=KILL"],
                    &["--user", "stop"],
                ];
                for args in commands {
                    let _ = std::process::Command::new("systemctl")
                        .args(args.iter().copied())
                        .arg(&name)
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                }
            });
        if let Err(error) = spawned {
            tracing::warn!(%error, "Could not schedule skopeo unit cleanup");
        }
    }
}

fn skopeo(arch: &str, stage: &Path, seconds: u64, unit: &str) -> Command {
    // The supervisor is UID 0 inside the mapped namespace. Registry tools
    // must see the real service account for its policy, credentials and
    // cache paths. Only the verified local layout enters the unpacker.
    let mut cmd = Command::new("/usr/bin/systemd-run");
    cmd.kill_on_drop(true)
        .current_dir(stage)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .args([
            "--user",
            "--wait",
            "--pipe",
            "--quiet",
            "--collect",
            "--service-type=exec",
            "--same-dir",
            "--expand-environment=no",
        ])
        .arg(format!("--unit={unit}"))
        .args([
            "--property=NoNewPrivileges=yes",
            "--property=UMask=0077",
            "--property=LimitFSIZE=536870912",
        ])
        .arg(format!("--property=RuntimeMaxSec={seconds}"))
        .arg(format!("--setenv=TMPDIR={}", stage.display()));
    // A transient unit inherits the user manager's environment, which can
    // differ from the runtime unit's. Pass only configured registry network
    // settings by name. Proxy credentials must never appear in argv.
    for name in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "NO_PROXY",
        "http_proxy",
        "https_proxy",
        "no_proxy",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
        "REGISTRY_AUTH_FILE",
        "DOCKER_CONFIG",
    ] {
        if std::env::var_os(name).is_some() {
            cmd.arg(format!("--setenv={name}"));
        }
    }
    cmd.args([
        "--",
        SKOPEO,
        "--override-os",
        "linux",
        "--override-arch",
        arch,
    ]);
    cmd
}

// The dir: transport preserves original config bytes, including Docker
// health checks. Repack only the local object names, never blob contents.
fn arrange(layout: &Path, digest: &str) -> io::Result<()> {
    let objects = layout.join("blobs/sha256");
    fs::create_dir_all(&objects)?;
    for file in fs::read_dir(layout)? {
        let file = file?;
        let name = file.file_name();
        if let Some(hex) = name
            .to_str()
            .filter(|s| s.len() == 64 && parse_id(s).is_ok())
        {
            super::check(file.file_type()?.is_file(), "invalid registry object")?;
            fs::rename(file.path(), objects.join(hex))?;
        }
    }
    let manifest = super::read(&layout.join("manifest.json"), super::admission::METADATA)?;
    let hex = parse_id(digest)?;
    super::check(
        super::sha(&manifest) == hex,
        "registry manifest digest mismatch",
    )?;
    fs::rename(layout.join("manifest.json"), objects.join(hex))
}

// Skopeo creates the directory and renames temporary blobs while the
// periodic scan is in progress. A directory entry can therefore disappear
// between readdir and stat. Only the live scan can tolerate that race.
// Once the writer exits, require a complete scan before admitting any blob.
#[derive(Clone, Copy)]
enum Scan {
    Downloading,
    Complete,
}

impl Scan {
    fn inspect<T>(self, result: io::Result<T>) -> io::Result<Option<T>> {
        match result {
            Err(e) if matches!(self, Self::Downloading) && e.kind() == io::ErrorKind::NotFound => {
                Ok(None)
            }
            other => other.map(Some),
        }
    }
}

fn check_budget(layout: &Path, scan: Scan) -> io::Result<()> {
    let Some(files) = scan.inspect(fs::read_dir(layout))? else {
        return Ok(());
    };
    let mut budget = (512u64 << 20) + 2 * super::admission::METADATA;
    for (index, file) in files.enumerate() {
        let Some(meta) = scan.inspect(file?.metadata())? else {
            continue;
        };
        super::check(
            index < 1056 && meta.is_file() && meta.len() <= budget,
            "registry image exceeds storage budget",
        )?;
        budget -= meta.len();
    }
    Ok(())
}

// External errors can contain registry credentials, signed blob URLs and
// attacker-controlled response text. Only expose known failure categories.
fn copy_failure(stderr: &[u8]) -> &'static str {
    let detail = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    for (pattern, reason) in [
        ("policy.json", "image trust policy unavailable"),
        ("rejected by policy", "image rejected by trust policy"),
        ("toomanyrequests", "registry rate limit"),
        ("429 too many requests", "registry rate limit"),
        ("unauthorized", "registry authentication required"),
        (
            "authentication required",
            "registry authentication required",
        ),
        ("manifest unknown", "manifest missing"),
        ("no such host", "registry name resolution failed"),
        ("certificate", "registry certificate validation failed"),
        ("permission denied", "permission denied"),
        ("no space left", "insufficient storage"),
        ("no such file", "file unavailable"),
        ("timeout", "network timeout"),
        ("connection", "network connection failed"),
        (
            "initializing destination",
            "destination initialization failed",
        ),
        ("initializing source", "source initialization failed"),
        ("writing blob", "blob write failed"),
        ("reading blob", "blob read failed"),
        ("digest", "digest verification failed"),
    ] {
        if detail.contains(pattern) {
            return reason;
        }
    }
    "registry copy error"
}

async fn abort_copy(unit: &mut SkopeoUnit, child: &mut tokio::process::Child) {
    unit.cleanup().await;
    if timeout(Duration::from_secs(5), child.wait()).await.is_err() {
        let _ = child.kill().await;
        let _ = timeout(Duration::from_secs(1), child.wait()).await;
    }
}

// Split a canonical image name into the registry API authority, repository
// and tag. Docker Hub's short form is normalized to its library namespace.
fn split_manifest_reference(name: &str) -> Option<(String, String, String)> {
    if name.contains("://") {
        return None;
    }
    let (authority, rest) = match name.split_once('/') {
        Some((first, rest))
            if first == "localhost" || first.contains('.') || first.contains(':') =>
        {
            (Some(first), rest)
        }
        _ => (None, name),
    };
    if rest.is_empty() {
        return None;
    }
    let (repository, reference) = match rest.rsplit_once(':') {
        Some((repo, tag)) if !repo.is_empty() && !tag.is_empty() && !tag.contains('/') => {
            (repo, tag)
        }
        _ => (rest, "latest"),
    };
    let authority = authority.unwrap_or("docker.io");
    let (api, repository) = match authority {
        "docker.io" | "index.docker.io" | "registry-1.docker.io" => (
            "registry-1.docker.io".to_owned(),
            if repository.contains('/') {
                repository.to_owned()
            } else {
                format!("library/{repository}")
            },
        ),
        other => (other.to_owned(), repository.to_owned()),
    };
    Some((api, repository, reference.to_owned()))
}

// Local, IP-literal and explicit-port authorities can use custom TLS, host
// mappings or plain HTTP; those stay on the skopeo path.
fn http_eligible(api: &str) -> bool {
    !(api.contains(':') || api == "localhost" || api.parse::<std::net::IpAddr>().is_ok())
}

fn bearer_params(header: &str) -> Option<Vec<(String, String)>> {
    let (scheme, rest) = header.trim().split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let mut params = Vec::new();
    for part in rest.split(',') {
        let Some((key, value)) = part.trim().split_once('=') else {
            continue;
        };
        let value = value.trim().trim_matches('"').replace("\\\"", "\"");
        params.push((key.trim().to_ascii_lowercase(), value));
    }
    Some(params)
}

fn param<'a>(params: &'a [(String, String)], key: &str) -> Option<&'a str> {
    params
        .iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.as_str())
}

// Pick the platform manifest digest and media type from an image index.
fn platform_digest(manifest: &Value, arch: &str) -> Option<(String, Option<String>)> {
    let entries = manifest.get("manifests")?.as_array()?;
    let entry = entries.iter().find(|entry| {
        let Some(platform) = entry.get("platform") else {
            return false;
        };
        if platform.get("os").and_then(Value::as_str) != Some("linux")
            || platform.get("architecture").and_then(Value::as_str) != Some(arch)
        {
            return false;
        }
        match platform.get("variant").and_then(Value::as_str) {
            None | Some("") => true,
            Some("v8") => arch == "arm64",
            Some(_) => false,
        }
    })?;
    let digest = entry.get("digest").and_then(Value::as_str)?;
    parse_id(digest).ok()?;
    Some((
        digest.to_owned(),
        entry
            .get("mediaType")
            .and_then(Value::as_str)
            .map(str::to_owned),
    ))
}

fn is_plain_manifest(media_type: Option<&str>) -> bool {
    matches!(
        media_type,
        Some(
            "application/vnd.oci.image.manifest.v1+json"
                | "application/vnd.docker.distribution.manifest.v2+json"
        )
    )
}

fn http_client() -> Option<&'static reqwest::Client> {
    static CLIENT: OnceLock<Option<reqwest::Client>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .user_agent(concat!("roka/", env!("CARGO_PKG_VERSION")))
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(60))
                .build()
                .ok()
        })
        .as_ref()
}

struct TokenEntry {
    header: String,
    until: Instant,
}

fn token_cache() -> &'static Mutex<HashMap<String, TokenEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<String, TokenEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cached_token(key: &str) -> Option<String> {
    let cache = token_cache().lock().unwrap_or_else(|e| e.into_inner());
    cache
        .get(key)
        .filter(|entry| entry.until > Instant::now())
        .map(|entry| entry.header.clone())
}

fn remember_token(key: &str, header: String, lifetime: Duration) {
    let mut cache = token_cache().lock().unwrap_or_else(|e| e.into_inner());
    if cache.len() >= 64 {
        let now = Instant::now();
        cache.retain(|_, entry| entry.until > now);
        while cache.len() >= 64 {
            let Some(expired) = cache
                .iter()
                .min_by_key(|(_, entry)| entry.until)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            cache.remove(&expired);
        }
    }
    cache.insert(
        key.to_owned(),
        TokenEntry {
            header,
            until: Instant::now() + lifetime,
        },
    );
}

fn authorized_get(
    client: &reqwest::Client,
    url: &str,
    accept: &str,
    token: Option<&str>,
) -> reqwest::RequestBuilder {
    let request = client.get(url).header(reqwest::header::ACCEPT, accept);
    match token {
        Some(header) => request.header(reqwest::header::AUTHORIZATION, header),
        None => request,
    }
}

// Resolve a public HTTPS registry's selected platform manifest digest in
// process. Returns None when the environment or registry needs the skopeo
// path; only a verified manifest digest is ever returned.
async fn http_resolve(name: &str, arch: &str) -> Option<String> {
    let (api, repo, reference) = split_manifest_reference(name)?;
    if !http_eligible(&api) {
        return None;
    }
    for var in [
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
        "REGISTRY_AUTH_FILE",
        "DOCKER_CONFIG",
    ] {
        if std::env::var_os(var).is_some() {
            return None;
        }
    }
    let client = http_client()?;
    let accept = "application/vnd.oci.image.index.v1+json, \
        application/vnd.docker.distribution.manifest.list.v2+json, \
        application/vnd.oci.image.manifest.v1+json, \
        application/vnd.docker.distribution.manifest.v2+json";
    let base = format!("https://{api}/v2/{repo}/manifests/");
    let url = format!("{base}{reference}");
    let key = format!("{api}|{repo}");
    let mut token = cached_token(&key);
    let mut response = authorized_get(client, &url, accept, token.as_deref())
        .send()
        .await
        .ok()?;
    if response.status().as_u16() == 401 {
        let challenge = response
            .headers()
            .get(reqwest::header::WWW_AUTHENTICATE)?
            .to_str()
            .ok()?
            .to_owned();
        let params = bearer_params(&challenge)?;
        let realm = param(&params, "realm")?;
        let mut token_url = reqwest::Url::parse(realm).ok()?;
        {
            let mut query = token_url.query_pairs_mut();
            if let Some(service) = param(&params, "service") {
                query.append_pair("service", service);
            }
            let scope = param(&params, "scope")
                .map(str::to_owned)
                .unwrap_or_else(|| format!("repository:{repo}:pull"));
            query.append_pair("scope", &scope);
        }
        let reply = client.get(token_url).send().await.ok()?;
        if !reply.status().is_success() {
            return None;
        }
        let body = reply.bytes().await.ok()?;
        let json: Value = serde_json::from_slice(&body).ok()?;
        let bearer = json
            .get("token")
            .or_else(|| json.get("access_token"))?
            .as_str()?
            .to_owned();
        let header = format!("Bearer {bearer}");
        let ttl = json
            .get("expires_in")
            .and_then(Value::as_u64)
            .unwrap_or(60)
            .clamp(30, 3600);
        remember_token(
            &key,
            header.clone(),
            Duration::from_secs(ttl.saturating_sub(15)),
        );
        response = authorized_get(client, &url, accept, Some(&header))
            .send()
            .await
            .ok()?;
        token = Some(header);
    }
    if !response.status().is_success() {
        return None;
    }
    let mut body = response.bytes().await.ok()?;
    let mut digest = hex::encode(Sha256::digest(&body));
    for _ in 0..4 {
        let value: Value = serde_json::from_slice(&body).ok()?;
        let Some((next, media_type)) = platform_digest(&value, arch) else {
            // A single manifest has no platform list: its own bytes pin it.
            return value
                .get("manifests")
                .is_none()
                .then(|| format!("sha256:{digest}"));
        };
        if is_plain_manifest(media_type.as_deref()) {
            // The index already names the immutable platform manifest.
            return Some(next);
        }
        let response = authorized_get(client, &format!("{base}{next}"), accept, token.as_deref())
            .send()
            .await
            .ok()?;
        if !response.status().is_success() {
            return None;
        }
        let content = response.bytes().await.ok()?;
        let actual = hex::encode(Sha256::digest(&content));
        if actual != parse_id(&next).ok()? {
            return None;
        }
        body = content;
        digest = actual;
    }
    None
}

async fn skopeo_resolve(name: &str, arch: &str, stage: &Path) -> Result<String, String> {
    wait_registry_host(name).await?;
    let mut unit = SkopeoUnit::new();
    let output = timeout(
        Duration::from_secs(90),
        skopeo(arch, stage, 90, &unit.name)
            .args([
                "inspect",
                "--no-tags",
                "--format",
                "{{.Digest}}",
                "--",
                &format!("docker://{name}"),
            ])
            .output(),
    )
    .await;
    match output {
        Ok(Ok(output)) if output.status.success() => {
            unit.disarm();
            Ok(String::from_utf8(output.stdout)
                .map_err(|_| "invalid registry response")?
                .trim()
                .to_owned())
        }
        Ok(Ok(_)) => {
            unit.cleanup().await;
            Err("could not resolve registry image digest".into())
        }
        Ok(Err(e)) => {
            unit.cleanup().await;
            Err(format!("could not start skopeo: {e}"))
        }
        Err(_) => {
            unit.cleanup().await;
            Err("registry lookup timed out".into())
        }
    }
}

pub(super) async fn resolve(
    source: &str,
    platform: Option<&str>,
    stage: &Path,
) -> Result<(String, &'static str), String> {
    let arch = super::runtime_architecture(platform)?;
    let (name, requested) = reference(source)?;
    checked_skopeo()?;
    let pin = match requested {
        Some(pin) => pin.to_owned(),
        None => {
            wait_registry_host(name).await?;
            match http_resolve(name, arch).await {
                Some(pin) => pin,
                None => skopeo_resolve(name, arch, stage).await?,
            }
        }
    };
    if !pin.starts_with("sha256:") || parse_id(&pin).is_err() {
        return Err("unsupported registry digest".into());
    }
    Ok((pinned(name, &pin), arch))
}

pub(super) async fn copy(source: &str, arch: &str, layout: &Path) -> Result<String, String> {
    let stage = layout.parent().ok_or("invalid image staging directory")?;
    // Work with fixed local names, independent of colons in user paths.
    let file = layout
        .file_name()
        .and_then(|p| p.to_str())
        .ok_or("invalid layout name")?;
    let pin = transfer(source, &format!("dir:{file}"), arch, stage, Some(layout)).await?;
    check_budget(layout, Scan::Complete)
        .and_then(|()| arrange(layout, &pin))
        .map_err(|e| e.to_string())?;
    Ok(pin)
}

fn destination(target: &str, digest: &str) -> Result<String, String> {
    let (name, requested) = reference(target)?;
    if let Some(pin) = requested {
        if pin != digest {
            return Err("push digest does not match the stored manifest".into());
        }
        return Ok(pinned(name, pin));
    }
    if !name.rsplit('/').next().is_some_and(|leaf| {
        leaf.split_once(':')
            .is_some_and(|(repo, tag)| !repo.is_empty() && !tag.is_empty())
    }) {
        return Err("push requires a tagged registry destination".into());
    }
    Ok(format!("docker://{name}"))
}

pub(super) async fn push(
    image: &super::Image,
    source: &Path,
    target: &str,
    stage: &Path,
) -> Result<String, String> {
    let dest = destination(target, &image.source_digest)?;
    checked_skopeo()?;
    let source = source.to_str().ok_or("invalid image transport path")?;
    let arch = image.manifest["architecture"]
        .as_str()
        .ok_or("missing image architecture")?;
    let digest = transfer(&format!("dir:{source}"), &dest, arch, stage, None).await?;
    if digest != image.source_digest {
        return Err("registry did not preserve the stored manifest digest".into());
    }
    Ok(digest)
}

// Only downloads create a new blob set. Uploads use an already admitted,
// leased, immutable dir: source and write only the resulting digest to stage.
async fn transfer(
    source: &str,
    destination: &str,
    arch: &str,
    stage: &Path,
    download: Option<&Path>,
) -> Result<String, String> {
    if let Some(name) = source.strip_prefix("docker://") {
        wait_registry_host(name).await?;
    }
    if let Some(name) = destination.strip_prefix("docker://") {
        wait_registry_host(name).await?;
    }
    let mut unit = SkopeoUnit::new();
    let mut child = match skopeo(arch, stage, 1200, &unit.name)
        .stderr(Stdio::piped())
        .stdout(Stdio::null())
        .args([
            "copy",
            "--preserve-digests",
            "--digestfile",
            "digest",
            "--",
            source,
            destination,
        ])
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            unit.cleanup().await;
            return Err(format!("could not start skopeo: {error}"));
        }
    };
    let mut stderr = child.stderr.take().expect("piped copy stderr");
    let mut diagnostic = Vec::new();
    let capture = async {
        use tokio::io::AsyncReadExt;
        (&mut stderr)
            .take(16 * 1024)
            .read_to_end(&mut diagnostic)
            .await?;
        tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await?;
        Ok::<_, io::Error>(())
    };
    let wait = async {
        let Some(layout) = download else {
            return child.wait().await;
        };
        loop {
            tokio::select! {
                status=child.wait()=>break status,
                _=tokio::time::sleep(Duration::from_millis(500))=>check_budget(layout, Scan::Downloading)?,
            }
        }
    };
    let joined = timeout(Duration::from_secs(1200), async {
        tokio::try_join!(wait, capture)
    })
    .await;
    let (status, ()) = match joined {
        Ok(Ok(value)) => value,
        Ok(Err(error)) => {
            abort_copy(&mut unit, &mut child).await;
            return Err(error.to_string());
        }
        Err(_) => {
            abort_copy(&mut unit, &mut child).await;
            return Err("registry transfer timed out".into());
        }
    };
    if !status.success() {
        unit.cleanup().await;
        return Err(format!(
            "failed to copy the registry image ({status}, {})",
            copy_failure(&diagnostic)
        ));
    }
    unit.disarm();
    let digest = super::read(&stage.join("digest"), 256).map_err(|e| e.to_string())?;
    let value = std::str::from_utf8(&digest)
        .map_err(|_| "invalid destination digest")?
        .trim();
    if !value.starts_with("sha256:") || parse_id(value).is_err() {
        return Err("invalid copied manifest digest".into());
    }
    Ok(value.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_live_budget_scans_tolerate_a_renamed_blob() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let layout = root.path().join("registry");
        check_budget(&layout, Scan::Downloading)?;
        assert!(check_budget(&layout, Scan::Complete).is_err());
        fs::create_dir(&layout)?;
        let temp = layout.join("temporary");
        fs::write(&temp, "layer")?;
        let entry = fs::read_dir(&layout)?.next().unwrap()?;
        fs::rename(temp, layout.join("digest"))?;
        assert!(Scan::Downloading.inspect(entry.metadata())?.is_none());
        assert!(Scan::Complete.inspect(entry.metadata()).is_err());
        check_budget(&layout, Scan::Complete)?;
        fs::create_dir(layout.join("invalid"))?;
        for scan in [Scan::Downloading, Scan::Complete] {
            assert!(check_budget(&layout, scan).is_err());
        }
        Ok(())
    }

    #[test]
    fn registry_pull_checks_its_executable_before_spawning() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("skopeo");
        assert!(
            require_skopeo(&path)
                .unwrap_err()
                .contains("/usr/bin/skopeo")
        );
        fs::write(&path, b"").unwrap();
        assert!(require_skopeo(&path).is_err());
        assert!(require_skopeo(Path::new("/bin/sh")).is_ok());
    }

    #[test]
    fn registry_diagnostics_omit_remote_text_and_credentials() {
        assert_eq!(
            copy_failure(b"reading blob https://host/private?token=secret: unauthorized"),
            "registry authentication required"
        );
        assert_eq!(
            copy_failure(b"private.example/secrets"),
            "registry copy error"
        );
        assert_eq!(
            copy_failure(b"open /etc/containers/policy.json: no such file"),
            "image trust policy unavailable"
        );
    }

    #[test]
    fn docker_dir_transport_preserves_config_identity_and_healthcheck() -> io::Result<()> {
        use super::super::{Mapping, admission, sha};
        use serde_json::json;
        use std::io::Write;

        let stage = tempfile::tempdir()?;
        let layout = stage.path().join("registry");
        fs::create_dir(&layout)?;
        let raw = [0u8; 1024];
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), Default::default());
        gzip.write_all(&raw)?;
        let layer = gzip.finish()?;
        let config = serde_json::to_vec(&json!({
            "architecture":if cfg!(target_arch="aarch64") {"arm64"} else {"amd64"},
            "os":"linux",
            "rootfs":{"type":"layers","diff_ids":[format!("sha256:{}",sha(&raw))]},
            "config":{"Healthcheck":{"Test":["CMD","true"]}}
        }))?;
        fs::write(layout.join(sha(&config)), &config)?;
        fs::write(layout.join(sha(&layer)), &layer)?;
        let manifest = serde_json::to_vec(&json!({
            "schemaVersion":2,
            "mediaType":"application/vnd.docker.distribution.manifest.v2+json",
            "config":{
                "mediaType":"application/vnd.docker.container.image.v1+json",
                "digest":format!("sha256:{}",sha(&config)), "size":config.len()
            },
            "layers":[{
                "mediaType":"application/vnd.docker.image.rootfs.diff.tar.gzip",
                "digest":format!("sha256:{}",sha(&layer)), "size":layer.len()
            }]
        }))?;
        fs::write(layout.join("manifest.json"), &manifest)?;
        let digest = format!("sha256:{}", sha(&manifest));
        check_budget(&layout, Scan::Complete)?;
        assert!(arrange(&layout, &format!("sha256:{}", sha(&layer))).is_err());
        arrange(&layout, &digest)?;
        let (admitted, _transport) = admission::stage(
            &layout,
            &stage.path().join("prepared"),
            &digest,
            &Mapping {
                uid: "0 1000 1".into(),
                gid: "0 1000 1".into(),
            },
        )?;
        assert_eq!(config, admitted);
        Ok(())
    }

    #[test]
    fn skopeo_units_are_unique_and_named_per_command() {
        let first = unit_name();
        let second = unit_name();
        assert_ne!(first, second);
        assert!(first.starts_with("roka-skopeo-") && first.ends_with(".service"));
        let stage = tempfile::tempdir().unwrap();
        let cmd = skopeo("amd64", stage.path(), 30, &first);
        let expected = format!("--unit={first}");
        assert!(
            cmd.as_std()
                .get_args()
                .any(|arg| arg.to_string_lossy() == expected)
        );
        for name in [
            "HTTPS_PROXY",
            "https_proxy",
            "SSL_CERT_FILE",
            "NO_PROXY",
            "REGISTRY_AUTH_FILE",
            "DOCKER_CONFIG",
        ] {
            let option = format!("--setenv={name}");
            let passed = cmd
                .as_std()
                .get_args()
                .find(|arg| arg.to_string_lossy().starts_with(&option));
            assert_eq!(
                passed,
                std::env::var_os(name).map(|_| std::ffi::OsStr::new(&option))
            );
        }
    }

    #[test]
    fn push_preserves_registry_ports_and_requires_an_explicit_matching_destination() {
        let pin = format!("sha256:{}", "a".repeat(64));
        assert_eq!(
            destination("registry.example:5443/team/app:v2", &pin).unwrap(),
            "docker://registry.example:5443/team/app:v2"
        );
        let pinned = format!("registry.example:5443/team/app@{pin}");
        assert_eq!(
            destination(&pinned, &pin).unwrap(),
            format!("docker://{pinned}")
        );
        assert!(destination(&pinned, &format!("sha256:{}", "b".repeat(64))).is_err());
        for invalid in [
            "registry.example:5443/team/app",
            "registry/app:",
            "file:///tmp:latest",
            "user:pass@registry/app:latest",
        ] {
            assert!(destination(invalid, &pin).is_err(), "{invalid}");
        }
    }

    #[test]
    fn manifest_reference_splits_registry_repository_and_tag() {
        assert_eq!(
            split_manifest_reference("docker.io/library/alpine:latest").unwrap(),
            (
                "registry-1.docker.io".to_owned(),
                "library/alpine".to_owned(),
                "latest".to_owned()
            )
        );
        assert_eq!(
            split_manifest_reference("alpine:latest").unwrap(),
            (
                "registry-1.docker.io".to_owned(),
                "library/alpine".to_owned(),
                "latest".to_owned()
            )
        );
        assert_eq!(
            split_manifest_reference("ghcr.io/org/app:v1").unwrap(),
            ("ghcr.io".to_owned(), "org/app".to_owned(), "v1".to_owned())
        );
        assert_eq!(
            split_manifest_reference("registry.example:5443/team/app").unwrap(),
            (
                "registry.example:5443".to_owned(),
                "team/app".to_owned(),
                "latest".to_owned()
            )
        );
        assert!(split_manifest_reference("file:///etc").is_none());
    }

    #[test]
    fn public_manifest_hosts_only_use_plain_https_defaults() {
        assert!(http_eligible("registry-1.docker.io"));
        assert!(http_eligible("ghcr.io"));
        assert!(!http_eligible("localhost"));
        assert!(!http_eligible("127.0.0.1"));
        assert!(!http_eligible("registry.example:5443"));
    }

    #[test]
    fn bearer_challenge_params_feed_the_token_request() {
        let params = bearer_params(
            r#"Bearer realm="https://auth.docker.io/token",service="registry.docker.io",scope="repository:library/alpine:pull""#,
        )
        .unwrap();
        assert_eq!(
            param(&params, "realm"),
            Some("https://auth.docker.io/token")
        );
        assert_eq!(param(&params, "service"), Some("registry.docker.io"));
        assert_eq!(
            param(&params, "scope"),
            Some("repository:library/alpine:pull")
        );
        assert!(bearer_params("Basic realm=\"registry\"").is_none());
    }

    #[test]
    fn platform_digest_picks_this_architecture_and_rejects_unknown() {
        let arm = "b".repeat(64);
        let x86 = "c".repeat(64);
        let index = serde_json::json!({
            "manifests": [
                {"digest": format!("sha256:{x86}"), "platform": {"os": "linux", "architecture": "amd64"}},
                {"digest": format!("sha256:{arm}"), "platform": {"os": "linux", "architecture": "arm64", "variant": "v8"}},
                {"digest": format!("sha256:{}", "d".repeat(64)), "platform": {"os": "unknown", "architecture": "unknown"}}
            ]
        });
        assert_eq!(
            platform_digest(&index, "arm64"),
            Some((format!("sha256:{arm}"), None))
        );
        assert_eq!(
            platform_digest(&index, "amd64"),
            Some((format!("sha256:{x86}"), None))
        );
        assert_eq!(platform_digest(&index, "riscv64"), None);
        let armv7 = serde_json::json!({
            "manifests": [
                {"digest": format!("sha256:{x86}"), "platform": {"os": "linux", "architecture": "arm64", "variant": "v7"}}
            ]
        });
        assert_eq!(platform_digest(&armv7, "arm64"), None);
        assert_eq!(
            platform_digest(&serde_json::json!({"config": {}}), "arm64"),
            None
        );
        assert!(is_plain_manifest(Some(
            "application/vnd.oci.image.manifest.v1+json"
        )));
        assert!(is_plain_manifest(Some(
            "application/vnd.docker.distribution.manifest.v2+json"
        )));
        assert!(!is_plain_manifest(Some(
            "application/vnd.oci.image.index.v1+json"
        )));
        assert!(!is_plain_manifest(None));
    }

    #[test]
    fn registry_hosts_match_docker_reference_normalization() {
        assert_eq!(registry_host("alpine:latest"), "registry-1.docker.io");
        assert_eq!(registry_host("library/alpine"), "registry-1.docker.io");
        assert_eq!(
            registry_host("docker.io/library/alpine"),
            "registry-1.docker.io"
        );
        assert_eq!(registry_host("ghcr.io/org/app:tag"), "ghcr.io");
        assert_eq!(registry_host("localhost:5000/app"), "localhost");
        assert_eq!(
            registry_host("registry.example:5443/team/app"),
            "registry.example"
        );
    }

    #[test]
    fn pin_preserves_registry_authority_and_forbids_other_transports() {
        assert_eq!(
            pinned("registry:5000/app:tag", "sha256:d"),
            "docker://registry:5000/app@sha256:d"
        );
        assert_eq!(
            pinned("registry:5000/app", "sha256:d"),
            "docker://registry:5000/app@sha256:d"
        );
        for name in [
            "file:///etc",
            "docker://--authfile",
            "r@sha256:zzz",
            "user:pass@registry/repo",
            "docker://a\n",
        ] {
            assert!(reference(name).is_err(), "{name}");
        }
    }
}
