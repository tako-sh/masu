mod image;
pub use image::ImageBuilder;

use std::collections::{BTreeMap, BTreeSet, HashMap};
#[cfg(target_os = "linux")]
use std::ffi::CString;
use std::fs::{self, File};
#[cfg(target_os = "linux")]
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tempfile::{NamedTempFile, SpooledData};

use crate::chmod::{Chmod, parse_octal_mode};
use crate::copy;
use crate::copy_stream::{CopyData, CopyHint, CopyTarget, CopyWriter};
use crate::dockerfile::{self, Instruction};
use crate::dockerignore::DockerIgnore as IgnoreRules;
use crate::exec::{self, MountSpec};
use crate::layer::{self, LinkTracker, TarBuilder};
use crate::plan::{BaseSpec, Plan, arg_declarations, parse_arg};
use crate::platform::Platform;
use crate::reference::ImageRef;
use crate::registry::{BaseImage, RegistryClient};
use crate::remote_add;
use crate::store::{CacheKind, Layer, LayerCompression, Store};
use crate::tarwrite::TarWriter;
use crate::unpack::{self, IdMap2};
use crate::{BuildError, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum NetworkMode {
    #[default]
    Default,
    None,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NamedBaseImage {
    pub config: Value,
    pub layers: Vec<Layer>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BuildOptions {
    pub context: PathBuf,
    /// Dockerfile path. Relative paths resolve against the build context.
    pub dockerfile: Option<PathBuf>,
    pub platform: Platform,
    pub target: Option<String>,
    pub build_args: BTreeMap<String, String>,
    pub no_cache: bool,
    /// Compression for newly created layers. Base layers keep their original encoding.
    #[serde(default)]
    pub compression: LayerCompression,
    /// Require registry-side reuse of base layers. Manifests and configs may
    /// still be fetched. Any stage that needs a registry base filesystem fails.
    /// Only valid with [`build_and_push`] or [`build_and_push_platforms`].
    #[serde(default)]
    pub remote_only: bool,
    /// Ignore cached tags and re-resolve base image references.
    pub pull: bool,
    pub network: NetworkMode,
    /// Override the builder store root.
    pub store: Option<PathBuf>,
    /// Extra image labels from the build front-end (Compose build.labels).
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// Named local build contexts for `FROM`, `COPY --from=<name>` and `RUN` mounts.
    #[serde(default)]
    pub named_contexts: BTreeMap<String, PathBuf>,
    /// Image metadata for named contexts that refer to a built service image.
    #[serde(default)]
    pub named_context_bases: BTreeMap<String, NamedBaseImage>,
    /// Build secrets available to `RUN --mount=type=secret,id=<id>`.
    /// Values are host paths (not secret bytes) so helper requests stay clean.
    #[serde(default)]
    pub secrets: BTreeMap<String, PathBuf>,
    /// Capture RUN output to a temporary log and report its tail on failure.
    /// Capture output for clients with their own progress UI.
    #[serde(default)]
    pub capture_output: bool,
    /// Per-RUN timeout in seconds; 0 disables the limit.
    #[serde(default = "default_run_timeout_secs")]
    pub run_timeout_secs: u64,
}

fn default_run_timeout_secs() -> u64 {
    1800
}

impl BuildOptions {
    pub fn new(context: impl Into<PathBuf>) -> Self {
        Self {
            context: context.into(),
            dockerfile: None,
            platform: Platform::default(),
            target: None,
            build_args: BTreeMap::new(),
            no_cache: false,
            compression: LayerCompression::default(),
            remote_only: false,
            pull: false,
            network: NetworkMode::Default,
            store: None,
            labels: BTreeMap::new(),
            named_contexts: BTreeMap::new(),
            named_context_bases: BTreeMap::new(),
            secrets: BTreeMap::new(),
            capture_output: false,
            run_timeout_secs: default_run_timeout_secs(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BuiltImage {
    pub store: Store,
    pub config_id: String,
    pub config: Value,
    pub config_bytes: Vec<u8>,
    pub layers: Vec<Layer>,
    pub platform: Platform,
}

impl BuiltImage {
    pub fn config_hex(&self) -> Result<&str> {
        self.config_id
            .strip_prefix("sha256:")
            .ok_or_else(|| BuildError::new("invalid config id"))
    }

    pub fn blob_path(&self, digest: &str) -> PathBuf {
        self.store.blob_path(digest)
    }

    /// Materialize this image's filesystem into an empty directory. Used for
    /// Compose service build contexts.
    pub fn materialize_rootfs(&self, destination: &Path) -> Result<()> {
        fs::create_dir_all(destination)?;
        let ids = IdMap2::detect();
        for layer in &self.layers {
            unpack::unpack_blob(&self.store, layer, destination, ids, false)?;
        }
        Ok(())
    }
}

fn build_store(root: Option<&Path>) -> Result<Store> {
    match root {
        Some(root) => Store::new(root.to_path_buf()),
        None => Store::from_env(),
    }
}

/// The published manifest and its contents. Base layers may only exist in
/// the registry, so this cannot be passed to the local exporters.
#[derive(Clone, Debug)]
pub struct PushedImage {
    pub manifest_digest: String,
    pub config_id: String,
    pub layers: Vec<Layer>,
    pub platform: Platform,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct RemoteBase {
    pub reference: ImageRef,
    pub layer_count: usize,
    pub remote_only: bool,
}

// Keep partial images internal, including across the rootless helper boundary.
#[derive(Serialize, Deserialize)]
struct PreparedImage {
    #[serde(flatten)]
    image: BuiltImage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    remote: Option<RemoteBase>,
}

pub async fn build(opts: BuildOptions) -> Result<BuiltImage> {
    Ok(prepare(opts, false).await?.image)
}

/// Build and publish without requiring a local copy of every base layer.
/// Use `build` and `push_images` when you also need a local export.
pub async fn build_and_push(opts: BuildOptions, destination: &ImageRef) -> Result<PushedImage> {
    crate::registry::validate_destination(destination)?;
    prepare(opts, true).await?.push(destination).await
}

impl PreparedImage {
    async fn push(self, destination: &ImageRef) -> Result<PushedImage> {
        let manifest_digest = publish(std::slice::from_ref(&self), destination).await?;
        Ok(PushedImage {
            manifest_digest,
            config_id: self.image.config_id,
            layers: self.image.layers,
            platform: self.image.platform,
        })
    }
}

/// Build the requested platforms in order and return the published digest.
/// The platform list overrides `opts.platform`. With multiple platforms the
/// tag points to an OCI index, published only after every build has succeeded.
pub async fn build_and_push_platforms(
    opts: BuildOptions,
    platforms: &[Platform],
    destination: &ImageRef,
) -> Result<String> {
    crate::registry::validate_destination(destination)?;
    if platforms.is_empty() {
        return Err(BuildError::new("at least one build platform is required"));
    }
    let mut seen = BTreeSet::new();
    for platform in platforms {
        // The supported variants (arm64/v8 and amd64/v1) are defaults.
        if !seen.insert((&platform.os, &platform.arch)) {
            return Err(BuildError::new(format!(
                "duplicate build platform {platform}"
            )));
        }
    }
    let mut prepared = Vec::with_capacity(platforms.len());
    for platform in platforms {
        let mut options = opts.clone();
        options.platform = platform.clone();
        prepared.push(
            prepare(options, true)
                .await
                .map_err(|e| e.context(platform))?,
        );
    }
    publish(&prepared, destination).await
}

async fn publish(prepared: &[PreparedImage], destination: &ImageRef) -> Result<String> {
    // Publish only from the parent. A failed helper invocation can be
    // retried locally without ever replaying a tag update. All build leases
    // stay active through the last manifest PUT.
    let registry = RegistryClient::new(prepared[0].image.store.clone())?;
    let images = prepared
        .iter()
        .map(|p| (&p.image, p.remote.as_ref()))
        .collect();
    registry.push_images(destination, images).await
}

fn start_build(root: Option<&Path>, remote_only: bool, push_only: bool) -> Result<Store> {
    if remote_only && !push_only {
        return Err(BuildError::new(
            "--remote-only requires a push-only build without local exports",
        ));
    }
    build_store(root)?.begin_build()
}

async fn prepare(opts: BuildOptions, push_only: bool) -> Result<PreparedImage> {
    // Hold a parent lease across the rootless helper's exit and the transfer
    // of its serialized image. File locks don't survive serialization.
    let store = start_build(opts.store.as_deref(), opts.remote_only, push_only)?;
    for base in opts.named_context_bases.values() {
        for layer in &base.layers {
            store.pin_blob(&layer.digest)?;
        }
    }
    let prepared = build_core(opts, store, push_only).await?;
    prepared.image.store.retain_output(&prepared.image.layers)?;
    Ok(prepared)
}

const HELPER_COMMAND: &str = "__roka-builder-helper";
static HELPER_ENABLED: AtomicBool = AtomicBool::new(false);

/// Opt this executable into rootless Linux builds with subordinate UID/GID mappings.
///
/// Call once at the start of `main`, before parsing arguments or starting an
/// async runtime. On a helper invocation this runs the build and exits. On a
/// normal invocation it enables re-execution of this same binary through
/// `unshare` for subsequent Dockerfile builds. No helper binary is searched
/// for on `PATH`. Other platforms ignore this call.
///
/// Without this opt-in, or when `unshare` cannot start the helper, builds run
/// in process. A non-root caller may then lack the IDs needed by `RUN` as a
/// non-root user.
///
/// ```no_run
/// roka_builder::enable_namespace_helper();
/// // Parse the application's arguments and start its runtime here.
/// ```
pub fn enable_namespace_helper() {
    #[cfg(target_os = "linux")]
    {
        if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new(HELPER_COMMAND)) {
            helper_main();
        }
        HELPER_ENABLED.store(true, Ordering::Relaxed);
    }
}

fn should_wrap_in_unshare() -> bool {
    cfg!(target_os = "linux")
        && HELPER_ENABLED.load(Ordering::Relaxed)
        && unsafe { libc::geteuid() } != 0
}

// Only re-exec the host that opted in. Searching for a helper could hand
// build arguments and secrets to another binary.
async fn build_via_unshare_helper(
    opts: &BuildOptions,
    lease: &str,
    push_only: bool,
) -> Option<Result<PreparedImage>> {
    use std::process::Command;
    let executable = std::env::current_exe().ok()?;
    let dir = tempfile::Builder::new()
        .prefix("roka-builder-helper-")
        .tempdir()
        .ok()?;
    let request_path = dir.path().join("request.json");
    let response_path = dir.path().join("response.json");
    let bytes = serde_json::to_vec(&(opts, lease)).ok()?;
    std::fs::write(&request_path, bytes).ok()?;
    let mut command = Command::new("unshare");
    command
        .args([
            "--map-auto",
            "--map-root-user",
            "--mount",
            "--propagation",
            "private",
        ])
        .arg(&executable)
        .arg(HELPER_COMMAND)
        .arg(&request_path)
        .arg(&response_path);
    if push_only {
        command.arg("--push-only");
    } else if PREPARE.get().is_some() {
        command.arg("--prepare-local");
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: pre_exec only performs an async-signal-safe prctl syscall.
        unsafe {
            command.pre_exec(|| {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let _ = command.status();
    if !response_path.is_file() {
        return None;
    }
    let response = std::fs::read(&response_path)
        .map_err(BuildError::from)
        .and_then(|bytes| {
            serde_json::from_slice(&bytes)
                .map_err(|e| BuildError::new(format!("parse helper response: {e}")))
        });
    Some(response.flatten())
}

/// Run an internal helper request and exit. Applications should call
/// [`enable_namespace_helper`] in `main` to opt in and dispatch requests.
pub fn helper_main() -> ! {
    helper_with_import(None)
}
fn helper_with_import(callback: Option<Prepare>) -> ! {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(std::ffi::OsStr::new(HELPER_COMMAND)) {
        std::process::exit(2);
    }
    let request_path = match args.next() {
        Some(path) => PathBuf::from(path),
        None => std::process::exit(2),
    };
    let response_path = match args.next() {
        Some(path) => PathBuf::from(path),
        None => std::process::exit(2),
    };
    let mode = args.next();
    if mode.as_deref() == Some(std::ffi::OsStr::new("--prepare-local"))
        && let Some(callback) = callback
    {
        prepare_local_image(callback);
    }
    let push_only = mode.as_deref() == Some(std::ffi::OsStr::new("--push-only"));
    let response = (|| -> Result<PreparedImage> {
        let bytes =
            std::fs::read(&request_path).map_err(|e| format!("read helper request: {e}"))?;
        let (opts, lease): (BuildOptions, String) =
            serde_json::from_slice(&bytes).map_err(|e| format!("parse helper request: {e}"))?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("start runtime: {e}"))?;
        let store = build_store(opts.store.as_deref())?.join_build(lease)?;
        store.retry_retired();
        runtime.block_on(build_core(opts, store, push_only))
    })();
    let exit = if response.is_ok() { 0 } else { 1 };
    if let Ok(bytes) = serde_json::to_vec(&response) {
        let _ = std::fs::write(response_path, bytes);
    }
    std::process::exit(exit);
}

async fn build_core(
    mut opts: BuildOptions,
    store: Store,
    push_only: bool,
) -> Result<PreparedImage> {
    let context = fs::canonicalize(&opts.context).map_err(|e| {
        BuildError::new(format!(
            "open build context {}: {e}",
            opts.context.display()
        ))
    })?;
    if !context.is_dir() {
        return Err(BuildError::new("build context must be a directory"));
    }
    opts.context = context.clone();
    let dockerfile = match &opts.dockerfile {
        Some(path) if path.is_absolute() => path.clone(),
        Some(path) => context.join(path),
        None => context.join("Dockerfile"),
    };
    if !dockerfile.is_file() {
        return Err(BuildError::new(format!(
            "Dockerfile not found: {}",
            dockerfile.display()
        )));
    }
    let text = fs::read_to_string(&dockerfile)
        .map_err(|e| BuildError::new(format!("read Dockerfile {}: {e}", dockerfile.display())))?;
    let instructions = dockerfile::parse(&text)?;
    let mut plan = Plan::parse(instructions, &opts)?;
    if should_wrap_in_unshare()
        && !plan.direct_scratch()
        && let Some(result) = build_via_unshare_helper(&opts, store.lease_name(), push_only).await
    {
        let mut prepared = result?;
        prepared.image.store = store;
        return Ok(prepared);
    }

    crate::store::ensure_free_space(store.root(), "image builder cache")?;
    let mut bases: HashMap<String, BaseImage> = HashMap::new();
    let references = std::mem::take(&mut plan.registry_bases);
    let mut deferred = None;
    if !references.is_empty() {
        let registry = RegistryClient::new(store.clone())?;
        use futures_util::stream::{self, StreamExt, TryStreamExt};
        let mut pulls = stream::iter(references)
            .map(|reference| {
                let registry = &registry;
                let plan = &plan;
                async move {
                    let reference = &reference;
                    let started = std::time::Instant::now();
                    let kind = plan.base_kind(reference);
                    let base = registry
                        .pull(reference, plan.platform.clone(), opts.pull, kind, push_only)
                        .await
                        .map_err(|e| {
                            BuildError::new(format!("pull {}: {e}", reference.canonical_name()))
                        })?;
                    trace(format!(
                        "pulled {} in {:?}",
                        base.reference.canonical_name(),
                        started.elapsed()
                    ));
                    Ok::<_, BuildError>(base)
                }
            })
            .buffer_unordered(3);
        while let Some(base) = pulls.try_next().await? {
            bases.insert(base.reference.canonical_name(), base);
        }
        drop(pulls);
        if push_only {
            deferred = Some(DeferredPulls {
                runtime: tokio::runtime::Handle::current(),
                registry,
            });
        }
    }
    let runtime = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        let handle = std::thread::Builder::new()
            .name("roka-builder".into())
            .spawn(move || {
                // ADD downloads run on the caller's runtime, including scratch
                // builds where no registry client is needed.
                let _guard = runtime.enter();
                run_build(opts, plan, store, context, dockerfile, bases, deferred)
            })
            .map_err(|e| BuildError::new(format!("start image builder thread: {e}")))?;
        handle
            .join()
            .map_err(|_| BuildError::new("image builder thread panicked"))?
    })
    .await
    .map_err(|e| BuildError::new(format!("image builder task failed: {e}")))?
}

fn trace_enabled() -> bool {
    std::env::var("ROKA_BUILDER_TRACE").as_deref() == Ok("1")
}

fn trace(message: impl AsRef<str>) {
    if trace_enabled() {
        eprintln!("[trace] {}", message.as_ref());
    }
}

fn isolate_mount_namespace() -> bool {
    #[cfg(target_os = "linux")]
    {
        unsafe {
            if libc::unshare(libc::CLONE_NEWNS) != 0 {
                return false;
            }
            let root = c"/";
            let null_c = std::ptr::null::<libc::c_char>();
            let null_v = std::ptr::null::<libc::c_void>();
            libc::mount(
                null_c,
                root.as_ptr(),
                null_c,
                libc::MS_REC | libc::MS_PRIVATE,
                null_v,
            ) == 0
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

fn load_context_ignore(context: &Path) -> Result<IgnoreRules> {
    let path = context.join(".dockerignore");
    if !path.is_file() {
        return Ok(IgnoreRules::default());
    }
    let text = fs::read_to_string(&path)
        .map_err(|e| BuildError::new(format!("read {}: {e}", path.display())))?;
    IgnoreRules::parse(&text)
}

/// Resolve the ignore rules used for COPY instructions in this build.
pub fn load_ignore(dockerfile: &Path, context: &Path) -> Result<IgnoreRules> {
    let mut specific = dockerfile.as_os_str().to_os_string();
    specific.push(".dockerignore");
    let specific = PathBuf::from(specific);
    let path = if specific.is_file() {
        Some(specific)
    } else {
        let fallback = context.join(".dockerignore");
        fallback.is_file().then_some(fallback)
    };
    let Some(path) = path else {
        return Ok(IgnoreRules::default());
    };
    let text = fs::read_to_string(&path)
        .map_err(|e| BuildError::new(format!("read {}: {e}", path.display())))?;
    IgnoreRules::parse(&text)
}

// A private extraction stays inside the build workspace. Only shared
// extractions can outlive the build, and must never be writable by a RUN.
enum ExtractedBase {
    Shared(PathBuf),
    Private(PathBuf),
}

impl ExtractedBase {
    fn path(&self) -> &Path {
        match self {
            Self::Shared(path) | Self::Private(path) => path,
        }
    }
}

// Emit up to 4000 characters of diagnostics without reading an entire
// failed compiler or package-manager run into memory.
fn output_tail(file: &File) -> std::io::Result<String> {
    use std::os::unix::fs::FileExt;
    const CHARS: usize = 4000;
    let mut end = file.metadata()?.len();
    let mut block = [0; CHARS * 4 + 4];
    while end > 0 {
        let start = end.saturating_sub(block.len() as u64);
        let bytes = &mut block[..(end - start) as usize];
        file.read_exact_at(bytes, start)?;
        if let Some(pos) = bytes.iter().rposition(|b| !b.is_ascii_whitespace()) {
            let tail_end = start + pos as u64 + 1;
            let tail_start = tail_end.saturating_sub(block.len() as u64);
            let tail = &mut block[..(tail_end - tail_start) as usize];
            file.read_exact_at(tail, tail_start)?;
            let text = String::from_utf8_lossy(tail);
            let text = text.trim_end();
            let first = text
                .char_indices()
                .rev()
                .nth(CHARS - 1)
                .map_or(0, |(i, _)| i);
            return Ok(text[first..].to_owned());
        }
        end = start;
    }
    Ok(String::new())
}

// Read the completed spool without sharing its seek position with the
// compressor. File::try_clone would share the offset on Unix.
#[cfg(target_os = "linux")]
struct TarReader<'a> {
    file: &'a File,
    offset: u64,
}

#[cfg(target_os = "linux")]
impl std::io::Read for TarReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        use std::os::unix::fs::FileExt;
        let n = self.file.read_at(buf, self.offset)?;
        self.offset += n as u64;
        Ok(n)
    }
}

struct StageTree {
    root: PathBuf,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    mount: Option<PathBuf>,
    // The tree is private to this stage. A completed RUN is the baseline
    // for the next one until an instruction writes or unpacks another layer.
    snapshot: Option<layer::Snapshot>,
}

impl StageTree {
    fn plain(root: PathBuf) -> Self {
        Self {
            root,
            mount: None,
            snapshot: None,
        }
    }

    #[cfg(target_os = "linux")]
    fn overlay(base: &Path, lower: &Path, delta: Option<&Path>) -> Result<Option<Self>> {
        let merged = base.join("merged");
        let upper = base.join("upper");
        let work = base.join("work");
        fs::create_dir_all(&merged)?;
        fs::create_dir_all(&upper)?;
        fs::create_dir_all(&work)?;
        if !mount_overlay(lower, delta, &upper, &work, &merged) {
            return Ok(None);
        }
        Ok(Some(Self {
            mount: Some(merged.clone()),
            root: merged,
            snapshot: None,
        }))
    }
}

// OverlayFS can break a lower hard link on copy-up, even when indexing
// was requested. Copy up one member and relink the others before the
// first build instruction. Paths come from a walk of the private upper.
#[cfg(target_os = "linux")]
fn restore_links(root: &Path, groups: &[Vec<PathBuf>]) -> std::io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    for group in groups {
        let first = root.join(&group[0]);
        for name in &group[1..] {
            let dest = root.join(name);
            let parent = dest.parent().unwrap();
            let meta = parent.metadata()?;
            let times = fs::FileTimes::new()
                .set_accessed(meta.accessed()?)
                .set_modified(meta.modified()?);
            fs::remove_file(&dest)?;
            fs::hard_link(&first, &dest)?;
            File::open(parent)?.set_times(times)?;
        }
        if first.symlink_metadata()?.nlink() != group.len() as u64 {
            return Err(std::io::Error::other("overlay failed to preserve links"));
        }
    }
    Ok(())
}

impl Drop for StageTree {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        if let Some(root) = &self.mount
            && let Ok(cpath) = CString::new(root.as_os_str().as_bytes())
        {
            unsafe {
                libc::umount2(cpath.as_ptr(), libc::MNT_DETACH);
            }
        }
    }
}

// Keep the RUN lock through publication. A partial group of copies must
// never combine artifacts from two executions of a nondeterministic RUN.
enum OutputCopies {
    Cached(Vec<Layer>),
    Building {
        key: String,
        count: usize,
        _lock: File,
    },
}

// Optional host callback. The builder itself has no runtime dependency.
// Re-execution passes only the opt-in flag, never a function pointer.
type Prepare = fn(&BuiltImage, &str, bool);
struct RuntimePrefix {
    image: BuiltImage,
    cwd: String,
    prepare: Prepare,
}

static PREPARE: std::sync::OnceLock<Prepare> = std::sync::OnceLock::new();
#[doc(hidden)]
pub fn prepare_local_image(callback: Prepare) {
    let _ = PREPARE.set(callback);
}

#[doc(hidden)]
pub fn enable_guest_helper(callback: Prepare) {
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new(HELPER_COMMAND)) {
        helper_with_import(Some(callback));
    }
    enable_namespace_helper();
}

// A snapshot of the next local directory COPY, never persisted. The RUN
// blob has to verify before its bytes can be consumed by the build.
struct LocalCopy {
    instruction: Instruction,
    source: String,
    destination: String,
    bytes: Vec<u8>,
}

struct StageState {
    local_copy: Option<LocalCopy>,
    output_parent: Option<String>,
    runtime_prefix: Option<RuntimePrefix>,
    outputs: Option<OutputCopies>,
    index: usize,
    base_count: usize,
    #[cfg(target_os = "linux")]
    reusable_prefix: usize,
    base_reference: Option<ImageRef>,
    base_kind: CacheKind,
    layers: Vec<Layer>,
    config: Map<String, Value>,
    history: Vec<Value>,
    args: BTreeMap<String, String>,
    cmd_set: bool,
    onbuild: Vec<Instruction>,
    tree: Option<StageTree>,
    // Independent final outputs missing from the private stage tree. Their
    // real compressed layers are already in the ordered image manifest.
    pending: Vec<(usize, String)>,
}

impl StageState {
    fn fresh_child(&self, cwd: &str, joined: &str) -> bool {
        if Path::new(joined).parent() != Some(Path::new(cwd))
            || self
                .pending
                .iter()
                .any(|(_, p)| Path::new(p) == Path::new(joined))
        {
            return false;
        }
        if !Path::new(cwd).is_absolute() || !Path::new(joined).is_absolute() {
            return false;
        }
        let Some(tree) = &self.tree else { return false };
        let mut parent = tree.root.clone();
        for part in cwd.split('/').filter(|s| !s.is_empty()) {
            if matches!(part, "." | "..") {
                return false;
            }
            parent.push(part);
            if !fs::symlink_metadata(&parent).is_ok_and(|m| m.is_dir()) {
                return false;
            }
        }
        fs::symlink_metadata(tree.root.join(joined.trim_start_matches('/')))
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    }

    fn ancestry(&self) -> Vec<&str> {
        self.layers.iter().map(|l| l.diff_id.as_str()).collect()
    }
}

// The build runs on its own OS thread. Reuse the caller's live runtime and
// authenticated client when an instruction first needs filesystem contents.
struct DeferredPulls {
    runtime: tokio::runtime::Handle,
    registry: RegistryClient,
}

struct CopyDestination {
    path: String,
    directory_mode: u32,
    key: Option<String>,
    last_used: Option<SystemTime>,
    previous: Vec<CopyHint>,
}

impl CopyDestination {
    fn remember(
        mut self,
        store: &Store,
        layer: Option<&Layer>,
        checkpoints: Option<Vec<u32>>,
    ) -> Result<()> {
        let Some(key) = &self.key else { return Ok(()) };
        if let Some((layer, checkpoints)) = layer.zip(checkpoints) {
            if !CopyHint::update(layer, checkpoints, &mut self.previous) {
                return Ok(());
            }
        } else if self.last_used.is_some() {
            return Ok(());
        }
        store.write_copy_destination(key, self.previous)
    }
}

struct Engine<'a> {
    cancelled: AtomicBool,
    opts: &'a BuildOptions,
    store: Store,
    workspace_path: PathBuf,
    context: PathBuf,
    ignore: IgnoreRules,
    ids: IdMap2,
    overlay: bool,
    bases: HashMap<String, BaseImage>,
    deferred: Option<DeferredPulls>,
    named_contexts: HashMap<String, PathBuf>,
}

fn run_build(
    opts: BuildOptions,
    plan: Plan,
    store: Store,
    context: PathBuf,
    dockerfile: PathBuf,
    bases: HashMap<String, BaseImage>,
    deferred: Option<DeferredPulls>,
) -> Result<PreparedImage> {
    let mount_ns = isolate_mount_namespace();
    let workspace = store.workdir()?;
    let ignore = load_ignore(&dockerfile, &context)?;
    let ids = IdMap2::detect();
    let mut named_contexts = HashMap::new();
    for (name, path) in &opts.named_contexts {
        if name.is_empty() || name.contains(['/', '\\', '=']) {
            return Err(BuildError::new(format!("invalid named context '{name}'")));
        }
        let canonical = fs::canonicalize(path).map_err(|e| {
            BuildError::new(format!("named context '{name}' at {}: {e}", path.display()))
        })?;
        if !canonical.is_dir() {
            return Err(BuildError::new(format!(
                "named context '{name}' at {} is not a directory",
                path.display()
            )));
        }
        named_contexts.insert(name.clone(), canonical);
    }
    let engine = Engine {
        cancelled: AtomicBool::new(false),
        opts: &opts,
        store,
        workspace_path: workspace.path().to_path_buf(),
        context,
        ignore,
        ids,
        overlay: mount_ns && cfg!(target_os = "linux"),
        bases,
        deferred,
        named_contexts,
    };
    let (stages, target) = engine.run_stages(&plan)?;
    let image = finish_image(
        engine.store.clone(),
        opts.platform,
        target.config,
        target.history,
        target.layers,
        opts.labels,
    )?;
    let remote = target.base_reference.map(|reference| RemoteBase {
        reference,
        layer_count: target.base_count,
        remote_only: opts.remote_only,
    });
    // Stage trees must unmount before the workspace is removed.
    drop(target.tree);
    drop(stages);
    drop(workspace);
    Ok(PreparedImage { image, remote })
}

fn take_onbuild(config: &mut Map<String, Value>) -> Result<Vec<Instruction>> {
    let Some(value) = config.remove("OnBuild") else {
        return Ok(Vec::new());
    };
    let items = match value {
        Value::Null => return Ok(Vec::new()),
        Value::Array(items) => items,
        _ => {
            return Err(BuildError::new(
                "invalid ONBUILD triggers in base image config",
            ));
        }
    };
    let mut triggers = Vec::new();
    for item in items {
        let text = item
            .as_str()
            .ok_or_else(|| BuildError::new("ONBUILD trigger must be a string"))?;
        let parsed = dockerfile::parse(text)?;
        if parsed.len() != 1 {
            return Err(BuildError::new(
                "ONBUILD trigger must contain one instruction",
            ));
        }
        let trigger = &parsed[0];
        if matches!(trigger.keyword.as_str(), "from" | "onbuild" | "maintainer") {
            return Err(BuildError::new(format!(
                "ONBUILD {} is not allowed",
                trigger.keyword.to_ascii_uppercase()
            )));
        }
        triggers.push(Instruction {
            line: 0,
            dependency_step: false,
            ..trigger.clone()
        });
    }
    Ok(triggers)
}

fn parse_health_duration(raw: &str) -> Result<u64> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(BuildError::new("empty HEALTHCHECK duration"));
    }
    let bytes = raw.as_bytes();
    let mut at = 0usize;
    let mut total = 0u64;
    while at < bytes.len() {
        let start = at;
        while at < bytes.len() && bytes[at].is_ascii_digit() {
            at += 1;
        }
        if at == start {
            return Err(BuildError::new(format!(
                "invalid HEALTHCHECK duration '{raw}'"
            )));
        }
        let value: u64 = std::str::from_utf8(&bytes[start..at])
            .ok()
            .and_then(|text| text.parse().ok())
            .ok_or_else(|| BuildError::new(format!("invalid HEALTHCHECK duration '{raw}'")))?;
        let unit_start = at;
        while at < bytes.len() && bytes[at].is_ascii_alphabetic() {
            at += 1;
        }
        let unit = std::str::from_utf8(&bytes[unit_start..at]).unwrap_or("");
        let multiplier = match unit {
            "ns" => 1u64,
            "us" | "µs" => 1_000,
            "ms" => 1_000_000,
            "s" => 1_000_000_000,
            "m" => 60 * 1_000_000_000,
            "h" => 3600 * 1_000_000_000,
            _ => {
                return Err(BuildError::new(format!(
                    "invalid HEALTHCHECK duration unit in '{raw}'"
                )));
            }
        };
        total = total
            .checked_add(
                value
                    .checked_mul(multiplier)
                    .ok_or_else(|| BuildError::new("HEALTHCHECK duration overflow"))?,
            )
            .ok_or_else(|| BuildError::new("HEALTHCHECK duration overflow"))?;
    }
    Ok(total)
}

fn finish_image(
    store: Store,
    platform: Platform,
    mut config: Map<String, Value>,
    history: Vec<Value>,
    layers: Vec<Layer>,
    labels: BTreeMap<String, String>,
) -> Result<BuiltImage> {
    if !labels.is_empty() {
        let mut merged = config
            .get("Labels")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        merged.extend(
            labels
                .into_iter()
                .map(|(key, value)| (key, Value::String(value))),
        );
        config.insert("Labels".into(), Value::Object(merged));
    }
    let diff_ids: Vec<_> = layers.iter().map(|l| &l.diff_id).collect();
    let mut root = Map::new();
    root.insert("architecture".into(), json!(platform.arch));
    root.insert("os".into(), json!("linux"));
    root.insert("config".into(), Value::Object(config));
    root.insert(
        "rootfs".into(),
        json!({"type": "layers", "diff_ids": diff_ids}),
    );
    if !history.is_empty() {
        root.insert("history".into(), Value::Array(history));
    }
    let config = Value::Object(root);
    let config_bytes = serde_json::to_vec(&config).map_err(|e| BuildError::new(e.to_string()))?;
    let config_id = format!("sha256:{}", crate::store::sha256_hex(&config_bytes));
    Ok(BuiltImage {
        store,
        config_id,
        config,
        config_bytes,
        layers,
        platform,
    })
}

fn scratch_config() -> Map<String, Value> {
    Map::from_iter([
        (
            "Env".into(),
            json!(["PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"]),
        ),
        ("WorkingDir".into(), json!("/")),
    ])
}

fn base_config(base: &Value) -> (Map<String, Value>, Vec<Value>) {
    let mut config = base
        .get("config")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for legacy in [
        "Image",
        "Hostname",
        "Domainname",
        "AttachStdin",
        "AttachStdout",
        "AttachStderr",
        "Tty",
        "OpenStdin",
        "StdinOnce",
    ] {
        config.remove(legacy);
    }
    config.retain(|_, value| !value.is_null());
    let history = base
        .get("history")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    (config, history)
}

fn env_vec(config: &Map<String, Value>) -> Vec<String> {
    config
        .get("Env")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect()
}

fn set_env(config: &mut Map<String, Value>, pairs: impl IntoIterator<Item = (String, String)>) {
    let mut env = env_vec(config);
    for (key, value) in pairs {
        let prefix = format!("{key}=");
        if let Some(existing) = env.iter_mut().find(|entry| entry.starts_with(&prefix)) {
            *existing = format!("{key}={value}");
        } else {
            env.push(format!("{key}={value}"));
        }
    }
    config.insert(
        "Env".into(),
        Value::Array(env.into_iter().map(Value::String).collect()),
    );
}

impl<'a> Engine<'a> {
    // Only the immutable prefix of an independent runtime stage may be
    // prepared early. Its final extension is still checked by the runtime.
    fn runtime_prefix(&self, stage: &StageState) -> Option<RuntimePrefix> {
        let prepare = *PREPARE.get()?;
        if !roka_dns::enabled() || !stage.layers.iter().any(|l| l.size >= 8 * 1024 * 1024) {
            return None;
        }
        let cwd = self.workdir(stage);
        if cwd == "/" || !cwd.starts_with('/') {
            return None;
        }
        let image = finish_image(
            self.store.clone(),
            self.opts.platform.clone(),
            stage.config.clone(),
            stage.history.clone(),
            stage.layers.clone(),
            BTreeMap::new(),
        )
        .ok()?;
        Some(RuntimePrefix {
            image,
            cwd,
            prepare,
        })
    }

    fn run_stages(&self, plan: &Plan) -> Result<(Vec<Option<StageState>>, StageState)> {
        let target = &plan.stages[plan.target];
        let prefix = plan.independent_prefix();
        std::thread::scope(|scope| {
            // One worker can prepare the runtime while its inputs build.
            // It has no access to unfinished stages, context or cache mounts.
            let worker = if prefix != 0
                && let Ok(mut stage) = self.initial_stage(target, &[])
                && stage.onbuild.is_empty()
            {
                std::thread::Builder::new()
                    .name("roka-target".into())
                    .spawn_scoped(scope, move || {
                        self.run_instructions(
                            &mut stage,
                            &target.instructions[..prefix],
                            &mut [],
                            plan,
                        )?;
                        if self.opts.no_cache
                            && let Some(run) = plan.stages[plan.target - 1].instructions.last()
                            && plan.output_copies(plan.target - 1, run).is_some()
                            && let Some(prefix) = self.runtime_prefix(&stage)
                        {
                            (prefix.prepare)(&prefix.image, &prefix.cwd, true);
                        }
                        Ok::<_, BuildError>(stage)
                    })
                    .ok()
            } else {
                None
            };
            // With an independent runtime setup we need its actual filesystem,
            // config and build args to key the final output group. Join before
            // taking the last RUN lock. A no-cache build can run in parallel
            // all the way through, since it never reads or writes a receipt.
            let deferred = (worker.is_some() && !self.opts.no_cache)
                .then(|| &plan.stages[plan.target - 1])
                .and_then(|s| {
                    s.instructions
                        .last()
                        .filter(|run| plan.output_copies(s.index, run).is_some())
                });
            let mut stages = Vec::with_capacity(plan.target);
            for stage_plan in &plan.stages[..plan.target] {
                if !plan.required[stage_plan.index] {
                    stages.push(None);
                    continue;
                }
                let result = self
                    .initial_stage(stage_plan, &stages)
                    .and_then(|mut stage| {
                        let mut commands = stage_plan.instructions.as_slice();
                        if stage_plan.index + 1 == plan.target && deferred.is_some() {
                            commands = &commands[..commands.len() - 1];
                        }
                        self.run_instructions(&mut stage, commands, &mut stages, plan)?;
                        Ok(stage)
                    });
                if result.is_err() {
                    self.cancelled.store(true, Ordering::Relaxed);
                }
                stages.push(Some(result?));
            }
            let (mut stage, mut offset) = if let Some(worker) = worker {
                (
                    worker
                        .join()
                        .map_err(|_| BuildError::new("target stage panicked"))??,
                    prefix,
                )
            } else {
                (self.initial_stage(target, &stages)?, 0)
            };
            if let Some(last) = deferred {
                let (producer, earlier) = stages.split_last_mut().expect("output stage");
                let producer = producer.as_mut().expect("required output stage");
                producer.runtime_prefix = self.runtime_prefix(&stage);
                producer.output_parent =
                    Some(self.filesystem_key(
                        &stage,
                        json!(["copy-parent-v1", stage.config, stage.args]),
                    ));
                self.run_instructions(producer, std::slice::from_ref(last), earlier, plan)?;
            }
            let first_output = stage.layers.len();
            if let Some(OutputCopies::Cached(layers)) = stages
                .last_mut()
                .and_then(Option::as_mut)
                .and_then(|s| s.outputs.as_mut())
            {
                offset += layers.len();
                for layer in layers.drain(..) {
                    self.append_cached(&mut stage, layer)?;
                    self.record_history(&mut stage, "copy", true);
                }
            }
            self.run_instructions(
                &mut stage,
                &target.instructions[offset..],
                &mut stages,
                plan,
            )?;
            if let Some(OutputCopies::Building { key, count, .. }) = stages
                .last()
                .and_then(Option::as_ref)
                .and_then(|s| s.outputs.as_ref())
            {
                self.store
                    .write_outputs(key, &stage.layers[first_output..first_output + count])?;
            }
            Ok((stages, stage))
        })
    }

    fn run_instructions(
        &self,
        stage: &mut StageState,
        instructions: &[Instruction],
        stages: &mut [Option<StageState>],
        plan: &Plan,
    ) -> Result<()> {
        if let BaseSpec::Registry(reference) = &plan.stages[stage.index].base {
            stage.base_kind = plan.base_kind(reference);
        }
        let triggers = std::mem::take(&mut stage.onbuild);
        for instruction in triggers.iter().chain(instructions) {
            let started = std::time::Instant::now();
            if !stage.pending.is_empty()
                && matches!(instruction.keyword.as_str(), "run" | "workdir" | "add")
            {
                self.materialize_stage(stage)?;
            }
            let result = self.execute_instruction(stage, instruction, stages, plan);
            if trace_enabled() {
                trace(format!(
                    "stage {} line {} {} took {:?}",
                    stage.index,
                    instruction.line,
                    instruction.keyword,
                    started.elapsed()
                ));
            }
            result.map_err(|e| {
                if instruction.line == 0 {
                    e.context(format!(
                        "ONBUILD {}",
                        instruction.keyword.to_ascii_uppercase()
                    ))
                } else {
                    e.context(format!(
                        "Dockerfile line {}: {}",
                        instruction.line,
                        instruction.keyword.to_ascii_uppercase()
                    ))
                }
            })?;
        }
        if let Some(tree) = &mut stage.tree {
            tree.snapshot = None;
        }
        Ok(())
    }

    fn initial_stage(
        &self,
        plan_stage: &crate::plan::StagePlan,
        stages: &[Option<StageState>],
    ) -> Result<StageState> {
        let mut state = StageState {
            local_copy: None,
            output_parent: None,
            runtime_prefix: None,
            outputs: None,
            index: plan_stage.index,
            base_count: 0,
            #[cfg(target_os = "linux")]
            reusable_prefix: 0,
            base_reference: None,
            base_kind: CacheKind::Application,
            layers: Vec::new(),
            config: Map::new(),
            history: Vec::new(),
            args: BTreeMap::new(),
            cmd_set: false,
            onbuild: Vec::new(),
            tree: None,
            pending: Vec::new(),
        };
        match &plan_stage.base {
            BaseSpec::Scratch => {
                state.config = scratch_config();
            }
            BaseSpec::Stage(source) => {
                let previous = stages
                    .get(*source)
                    .and_then(Option::as_ref)
                    .ok_or_else(|| BuildError::new(format!("unknown parent stage {source}")))?;
                state.layers = previous.layers.clone();
                // Share only the original image. A FROM of a build stage can
                // include application files that change on every rebuild.
                state.base_count = previous.base_count;
                state.base_reference = previous.base_reference.clone();
                state.base_kind = previous.base_kind;
                state.config = previous.config.clone();
                state.history = previous.history.clone();
                state.args = previous.args.clone();
                state.onbuild = take_onbuild(&mut state.config)?;
            }
            BaseSpec::Registry(reference) => {
                let base = self.bases.get(&reference.canonical_name()).ok_or_else(|| {
                    BuildError::new(format!(
                        "base image {} was not prepared",
                        reference.canonical_name()
                    ))
                })?;
                let (mut config, history) = base_config(&base.config);
                state.onbuild = take_onbuild(&mut config)?;
                state.layers = base.layers.clone();
                state.base_count = state.layers.len();
                if self.deferred.is_some() {
                    state.base_reference = Some(reference.clone());
                }
                state.config = config;
                state.history = history;
            }
            BaseSpec::NamedContext(name) => {
                let Some(base) = self.opts.named_context_bases.get(name) else {
                    // Local contexts have a filesystem but no image config.
                    let root = &self.named_contexts[name];
                    let ignore = load_context_ignore(root)?;
                    let layer = crate::LayerBuilder::new()
                        .directory(root, "/")
                        .build_filtered(
                            &self.store,
                            self.opts.compression,
                            self.opts.no_cache,
                            Some(&ignore),
                        )?;
                    state.config = scratch_config();
                    state.layers.push(layer);
                    self.record_history(&mut state, "from", true);
                    return Ok(state);
                };
                let (mut config, history) = base_config(&base.config);
                state.onbuild = take_onbuild(&mut config)?;
                state.layers = base.layers.clone();
                state.base_count = state.layers.len();
                state.config = config;
                state.history = history;
            }
        }
        Ok(state)
    }

    fn record_history(&self, stage: &mut StageState, keyword: &str, produced_layer: bool) {
        stage.history.push(json!({
            "created_by": format!("{} (roka-builder)", keyword.to_ascii_uppercase()),
            "empty_layer": !produced_layer,
        }));
    }

    fn vars(&self, stage: &StageState) -> BTreeMap<String, String> {
        let mut vars = BTreeMap::new();
        for entry in env_vec(&stage.config) {
            if let Some((key, value)) = entry.split_once('=') {
                vars.insert(key.to_string(), value.to_string());
            }
        }
        for (key, value) in &stage.args {
            vars.entry(key.clone()).or_insert_with(|| value.clone());
        }
        vars
    }

    fn workdir(&self, stage: &StageState) -> String {
        stage
            .config
            .get("WorkingDir")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("/")
            .to_string()
    }

    fn env_for_run(
        &self,
        stage: &StageState,
        run_user: Option<&exec::RunUser>,
        resolved: bool,
    ) -> Vec<String> {
        const PROXY_BUILD_ARGS: &[&str] = &[
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "FTP_PROXY",
            "NO_PROXY",
            "ALL_PROXY",
            "http_proxy",
            "https_proxy",
            "ftp_proxy",
            "no_proxy",
            "all_proxy",
        ];
        let mut env = env_vec(&stage.config);
        let mut present: BTreeSet<String> = env
            .iter()
            .filter_map(|e| e.split_once('=').map(|(k, _)| k.to_string()))
            .collect();
        for (key, value) in &stage.args {
            if present.insert(key.clone()) {
                env.push(format!("{key}={value}"));
            }
        }
        for key in PROXY_BUILD_ARGS {
            if present.contains(*key) {
                continue;
            }
            if let Some(value) = self.opts.build_args.get(*key) {
                present.insert((*key).to_string());
                env.push(format!("{key}={value}"));
            }
        }
        if !present.contains("PATH") {
            env.push("PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into());
        }
        if !present.contains("HOME") {
            let home = if resolved {
                match run_user {
                    Some(user) => user
                        .home
                        .clone()
                        .or_else(|| (user.uid == 0).then(|| "/root".to_string()))
                        .unwrap_or_else(|| "/".to_string()),
                    None => "/root".to_string(),
                }
            } else {
                // Cache keys are computed before materializing the stage. The
                // passwd-derived home is covered by the layer ancestry in the
                // key, so a stable placeholder is sufficient here.
                let raw = stage
                    .config
                    .get("User")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .trim();
                let user_part = raw.split_once(':').map_or(raw, |(user, _)| user);
                let root = raw.is_empty()
                    || matches!(
                        raw,
                        "0" | "0:0" | "root" | "root:root" | "0:root" | "root:0"
                    )
                    || user_part == "root"
                    || user_part.parse::<u64>().ok() == Some(0);
                if root {
                    "/root".to_string()
                } else {
                    "__passwd_home__".to_string()
                }
            };
            env.push(format!("HOME={home}"));
        }
        env
    }

    fn execute_instruction(
        &self,
        stage: &mut StageState,
        instruction: &Instruction,
        stages: &mut [Option<StageState>],
        plan: &Plan,
    ) -> Result<()> {
        let keyword = instruction.keyword.as_str();
        if keyword != "run"
            && let Some(tree) = &mut stage.tree
        {
            tree.snapshot = None;
        }
        match keyword {
            "arg" => {
                let mut vars = self.vars(stage);
                for arg in arg_declarations(&instruction.args) {
                    if let Some((name, value)) =
                        parse_arg(arg, &vars, self.opts, &plan.global_args)?
                    {
                        vars.insert(name.clone(), value.clone());
                        stage.args.insert(name, value);
                    }
                }
                Ok(())
            }
            "env" => {
                let vars = self.vars(stage);
                let pairs = parse_key_values(&instruction.args, &vars, true)?;
                set_env(&mut stage.config, pairs);
                self.record_history(stage, keyword, false);
                Ok(())
            }
            "label" => {
                let vars = self.vars(stage);
                let pairs = parse_key_values(&instruction.args, &vars, true)?;
                let mut labels = stage
                    .config
                    .get("Labels")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                for (key, value) in pairs {
                    labels.insert(key, Value::String(value));
                }
                stage.config.insert("Labels".into(), Value::Object(labels));
                self.record_history(stage, keyword, false);
                Ok(())
            }
            "workdir" => self.exec_workdir(stage, instruction),
            "cmd" => {
                let argv = self.command_value(stage, &instruction.args, instruction.line)?;
                stage.config.insert("Cmd".into(), json!(argv));
                stage.cmd_set = true;
                self.record_history(stage, keyword, false);
                Ok(())
            }
            "entrypoint" => {
                let argv = self.command_value(stage, &instruction.args, instruction.line)?;
                stage.config.insert("Entrypoint".into(), json!(argv));
                if !stage.cmd_set {
                    stage.config.remove("Cmd");
                }
                self.record_history(stage, keyword, false);
                Ok(())
            }
            "shell" => {
                if !instruction.args.trim_start().starts_with('[') {
                    return Err(BuildError::new("SHELL requires a JSON array"));
                }
                let argv = dockerfile::parse_json_strings(&instruction.args, instruction.line)?;
                if argv.is_empty() {
                    return Err(BuildError::new("SHELL array cannot be empty"));
                }
                stage.config.insert("Shell".into(), json!(argv));
                self.record_history(stage, keyword, false);
                Ok(())
            }
            "user" => {
                let vars = self.vars(stage);
                let value = dockerfile::expand_value(&instruction.args, &vars)?;
                let value = value.trim();
                if value.is_empty() || value.split_whitespace().count() != 1 {
                    return Err(BuildError::new(
                        "USER requires one user or user:group value",
                    ));
                }
                stage.config.insert("User".into(), json!(value));
                self.record_history(stage, keyword, false);
                Ok(())
            }
            "stopsignal" => {
                let vars = self.vars(stage);
                let values = dockerfile::expand_words(&instruction.args, &vars)?;
                if values.len() != 1 || values[0].is_empty() {
                    return Err(BuildError::new("STOPSIGNAL requires one signal"));
                }
                stage.config.insert("StopSignal".into(), json!(values[0]));
                self.record_history(stage, keyword, false);
                Ok(())
            }
            "expose" => self.exec_expose(stage, instruction),
            "volume" => self.exec_volume(stage, instruction),
            "copy" => self.exec_copy(stage, instruction, stages, plan, false),
            "add" => self.exec_copy(stage, instruction, stages, plan, true),
            "run" => self.exec_run(stage, instruction, stages, plan),
            "healthcheck" => self.exec_healthcheck(stage, instruction),
            "onbuild" => self.exec_onbuild(stage, instruction),
            "maintainer" => {
                self.record_history(stage, keyword, false);
                Ok(())
            }
            other => Err(BuildError::new(format!(
                "unknown Dockerfile instruction '{}'",
                other.to_ascii_uppercase()
            ))),
        }
    }

    fn exec_onbuild(&self, stage: &mut StageState, instruction: &Instruction) -> Result<()> {
        // Keep the original delimiter quoting and defer expansion to the
        // child stage, just as for any other ONBUILD instruction.
        let mut trigger = instruction.args.trim().to_owned();
        for heredoc in &instruction.heredocs {
            trigger.push('\n');
            trigger.push_str(&heredoc.content);
            trigger.push_str(&heredoc.marker);
        }
        let parsed = dockerfile::parse(&trigger)?;
        if parsed.len() != 1 {
            return Err(BuildError::new("ONBUILD requires exactly one instruction"));
        }
        let trigger_instruction = &parsed[0];
        if matches!(
            trigger_instruction.keyword.as_str(),
            "from" | "onbuild" | "maintainer"
        ) {
            return Err(BuildError::new(format!(
                "ONBUILD {} is not allowed",
                trigger_instruction.keyword.to_ascii_uppercase()
            )));
        }
        let mut triggers = stage
            .config
            .get("OnBuild")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        triggers.push(Value::String(trigger));
        stage
            .config
            .insert("OnBuild".into(), Value::Array(triggers));
        self.record_history(stage, "onbuild", false);
        Ok(())
    }

    fn exec_healthcheck(&self, stage: &mut StageState, instruction: &Instruction) -> Result<()> {
        let mut rest = instruction.args.trim();
        if rest.eq_ignore_ascii_case("NONE") {
            stage
                .config
                .insert("Healthcheck".into(), json!({"Test": ["NONE"]}));
            self.record_history(stage, "healthcheck", false);
            return Ok(());
        }
        let mut options = Map::new();
        while rest.starts_with("--") {
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            let token = &rest[..end];
            let (name, value) = token
                .split_once('=')
                .ok_or_else(|| BuildError::new(format!("invalid HEALTHCHECK option '{token}'")))?;
            let key = match name {
                "--interval" => "Interval",
                "--timeout" => "Timeout",
                "--start-period" => "StartPeriod",
                "--start-interval" => "StartInterval",
                "--retries" => "Retries",
                other => {
                    return Err(BuildError::new(format!(
                        "unknown HEALTHCHECK option '{other}'"
                    )));
                }
            };
            if options.contains_key(key) {
                return Err(BuildError::new(format!(
                    "duplicate HEALTHCHECK option '{name}'"
                )));
            }
            let value = if key == "Retries" {
                let retries: u64 = value.parse().map_err(|_| {
                    BuildError::new(format!("invalid HEALTHCHECK retries '{value}'"))
                })?;
                json!(retries)
            } else {
                json!(parse_health_duration(value)?)
            };
            options.insert(key.to_string(), value);
            rest = rest[end..].trim_start();
        }
        let cmd = rest
            .strip_prefix("CMD")
            .or_else(|| rest.strip_prefix("cmd"))
            .ok_or_else(|| BuildError::new("HEALTHCHECK requires CMD or NONE"))?;
        if !cmd.is_empty() && !cmd.starts_with(char::is_whitespace) {
            return Err(BuildError::new("HEALTHCHECK requires CMD or NONE"));
        }
        let cmd = cmd.trim();
        if cmd.is_empty() {
            return Err(BuildError::new("HEALTHCHECK CMD requires a command"));
        }
        let test = if cmd.starts_with('[') {
            let mut values = vec!["CMD".to_string()];
            values.extend(dockerfile::parse_json_strings(cmd, instruction.line)?);
            values
        } else {
            vec!["CMD-SHELL".to_string(), cmd.to_string()]
        };
        if test.len() < 2 {
            return Err(BuildError::new("HEALTHCHECK CMD requires a command"));
        }
        let mut health = options;
        health.insert("Test".into(), json!(test));
        stage
            .config
            .insert("Healthcheck".into(), Value::Object(health));
        self.record_history(stage, "healthcheck", false);
        Ok(())
    }
    fn command_value(&self, stage: &StageState, args: &str, line: usize) -> Result<Vec<String>> {
        let trimmed = args.trim();
        if trimmed.starts_with('[') {
            return dockerfile::parse_json_strings(trimmed, line);
        }
        let shell = stage
            .config
            .get("Shell")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .filter(|shell| !shell.is_empty())
            .unwrap_or_else(|| vec!["/bin/sh".into(), "-c".into()]);
        let mut argv = shell;
        argv.push(trimmed.to_string());
        Ok(argv)
    }

    fn exec_expose(&self, stage: &mut StageState, instruction: &Instruction) -> Result<()> {
        let vars = self.vars(stage);
        let values = dockerfile::expand_words(&instruction.args, &vars)?;
        if values.is_empty() {
            return Err(BuildError::new("EXPOSE requires a port"));
        }
        let mut ports = stage
            .config
            .get("ExposedPorts")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        for value in values {
            let (port, proto) = match value.split_once('/') {
                Some((port, proto)) => (port, proto.to_ascii_lowercase()),
                None => (value.as_str(), "tcp".to_string()),
            };
            if !matches!(proto.as_str(), "tcp" | "udp" | "sctp") {
                return Err(BuildError::new(format!(
                    "invalid EXPOSE protocol '{proto}'"
                )));
            }
            let valid = match port.split_once('-') {
                Some((start, end)) => {
                    let start: u16 = start
                        .parse()
                        .map_err(|_| BuildError::new(format!("invalid EXPOSE port '{value}'")))?;
                    let end: u16 = end
                        .parse()
                        .map_err(|_| BuildError::new(format!("invalid EXPOSE port '{value}'")))?;
                    start > 0 && start <= end
                }
                None => {
                    let port: u16 = port
                        .parse()
                        .map_err(|_| BuildError::new(format!("invalid EXPOSE port '{value}'")))?;
                    port > 0
                }
            };
            if !valid {
                return Err(BuildError::new(format!("invalid EXPOSE port '{value}'")));
            }
            ports.insert(format!("{port}/{proto}"), json!({}));
        }
        stage
            .config
            .insert("ExposedPorts".into(), Value::Object(ports));
        self.record_history(stage, "expose", false);
        Ok(())
    }

    fn exec_volume(&self, stage: &mut StageState, instruction: &Instruction) -> Result<()> {
        let trimmed = instruction.args.trim();
        let values = if trimmed.starts_with('[') {
            dockerfile::parse_json_strings(trimmed, instruction.line)?
        } else {
            let vars = self.vars(stage);
            dockerfile::expand_words(&instruction.args, &vars)?
        };
        if values.is_empty() {
            return Err(BuildError::new("VOLUME requires a path"));
        }
        let mut volumes = stage
            .config
            .get("Volumes")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        for value in values {
            if !value.starts_with('/') {
                return Err(BuildError::new(format!(
                    "VOLUME path must be absolute: '{value}'"
                )));
            }
            let path = exec::normalize_image_path(&value)?;
            volumes.insert(path, json!({}));
        }
        stage
            .config
            .insert("Volumes".into(), Value::Object(volumes));
        self.record_history(stage, "volume", false);
        Ok(())
    }

    fn filesystem_key(&self, stage: &StageState, input: Value) -> String {
        self.ancestry_key(stage.ancestry(), input)
    }

    fn ancestry_key(&self, layers: Vec<&str>, input: Value) -> String {
        self.opts.compression.cache_key(&json!([
            self.opts.platform.to_string(),
            self.ids.uids,
            self.ids.gids,
            layers,
            input,
        ]))
    }

    // A previous destination receipt only predicts whether a tree will
    // fit. Use the normal ordered walker, ignore rules, metadata and links.
    // Any failed or oversized read is discarded and retried in order.
    fn read_next_copy(
        &self,
        stage: &StageState,
        layer: &Layer,
        next: &Instruction,
    ) -> Option<LocalCopy> {
        if next.keyword != "copy"
            || !next.heredocs.is_empty()
            || next.args.trim_start().starts_with("--")
            || next.args.trim_start().starts_with('[')
        {
            return None;
        }
        let args = dockerfile::expand_words(&next.args, &self.vars(stage)).ok()?;
        let [source, dest] = args.as_slice() else {
            return None;
        };
        if source.contains(['*', '?', '[']) {
            return None;
        }
        let cwd = self.workdir(stage);
        let joined = exec::join_image_path(&cwd, dest).ok()?;
        let as_dir = dest.ends_with('/') || dest == "." || joined == cwd || joined == "/";
        let mut ancestry = stage.ancestry();
        ancestry.push(&layer.diff_id);
        let key = self.ancestry_key(ancestry, json!(["copy-dest-v0", joined, as_dir]));
        let (_, hints) = self.store.read_copy_destination(&key)?;
        let size = hints
            .first()?
            .checkpoints
            .len()
            .checked_add(1)?
            .checked_mul(128 * 1024)?;
        if size > 8 * 1024 * 1024 {
            return None;
        }
        let source = copy::expand_source(&self.context, source, false).ok()?;
        let [file] = source.as_slice() else {
            return None;
        };
        if !fs::symlink_metadata(self.context.join(&file.path))
            .ok()?
            .is_dir()
        {
            return None;
        }
        let path = joined.trim_start_matches('/');
        copy::validate_image_dest(path).ok()?;
        let mode = copy::CopyMode {
            linked: false,
            owner: None,
            mode: None,
            directory_mode: None,
            parents: None,
            preserve_owner: false,
            ignore: Some(&self.ignore),
            exclude: None,
        };
        let mut bytes = vec![0; size];
        let mut writer = TarWriter::new(std::io::Cursor::new(bytes.as_mut_slice()));
        let mut emitted = 0;
        copy::emit_source(
            &mut writer,
            &mut LinkTracker::for_copy(false),
            &self.context,
            &file.path,
            &file.logical,
            path,
            &mode,
            self.ids,
            &mut emitted,
            &mut None,
        )
        .ok()?;
        if emitted == 0 {
            return None;
        }
        let length = writer.finish().ok()?.position() as usize;
        bytes.truncate(length);
        Some(LocalCopy {
            instruction: next.clone(),
            source: file.path.clone(),
            destination: path.to_owned(),
            bytes,
        })
    }

    // A cached instruction can append its layer without unpacking any of
    // its ancestors. A later miss will materialize the full chain once.
    fn reuse_step(
        &self,
        stage: &mut StageState,
        key: &str,
        keyword: &str,
        next: Option<&Instruction>,
    ) -> Result<bool> {
        let Some(receipt) = self.store.read_step(key) else {
            return Ok(false);
        };
        let produced = receipt.is_some();
        if let Some(layer) = receipt {
            if layer.media_type != self.opts.compression.media_type() {
                return Ok(false);
            }
            let (valid, preview) = if let Some(next) = next
                && layer.size >= 8 * 1024 * 1024
                && stage.tree.is_none()
                && roka_dns::enabled()
            {
                std::thread::scope(|scope| {
                    let Ok(verify) = std::thread::Builder::new()
                        .spawn_scoped(scope, || self.store.verify_blob(&layer))
                    else {
                        return (self.store.verify_blob(&layer), None);
                    };
                    let local = self.read_next_copy(stage, &layer, next);
                    (
                        verify
                            .join()
                            .unwrap_or_else(|_| self.store.verify_blob(&layer)),
                        local,
                    )
                })
            } else {
                (self.store.verify_blob(&layer), None)
            };
            if !valid {
                if layer.digest_hex().is_ok() {
                    let _ = fs::remove_file(self.store.blob_path(&layer.digest));
                }
                return Ok(false);
            }
            stage.local_copy = preview;
            // Keep only a large, already verified RUN result. A COPY in a
            // later stage frequently contains the same dependencies again.
            #[cfg(target_os = "linux")]
            if keyword == "run" && stage.tree.is_none() && layer.size >= 8 * 1024 * 1024 {
                stage.reusable_prefix = stage.layers.len() + 1;
            }
            self.append_cached(stage, layer)?;
        }
        self.record_history(stage, keyword, produced);
        Ok(true)
    }

    fn exec_workdir(&self, stage: &mut StageState, instruction: &Instruction) -> Result<()> {
        let vars = self.vars(stage);
        let words = dockerfile::expand_words(&instruction.args, &vars)?;
        if words.is_empty() {
            return Err(BuildError::new("WORKDIR requires a path"));
        }
        let raw = if words.len() == 1 {
            words[0].clone()
        } else {
            words.join(" ")
        };
        let cwd = self.workdir(stage);
        let path = exec::join_image_path(&cwd, &raw)?;
        let user_setting = stage
            .config
            .get("User")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        let key = (!self.opts.no_cache && !stage.layers.is_empty())
            .then(|| self.filesystem_key(stage, json!(["workdir-v0", path, user_setting])));
        if let Some(key) = &key
            && self.reuse_step(stage, key, "workdir", None)?
        {
            stage.config.insert("WorkingDir".into(), json!(path));
            return Ok(());
        }
        self.materialize_stage(stage)?;
        let root = stage.tree.as_ref().expect("materialized").root.clone();
        let workdir_user = self.resolve_run_user_unmapped(stage, &user_setting)?;
        let (workdir_uid, workdir_gid) = workdir_user
            .as_ref()
            .map(|user| (u64::from(user.uid), u64::from(user.gid)))
            .unwrap_or((0, 0));
        let rel = path.trim_start_matches('/');
        let resolved_rel = if rel.is_empty() {
            String::new()
        } else {
            copy::resolve_path_below(&root, rel, true, true)?.unwrap_or_default()
        };
        let mut current = root.clone();
        let mut missing = false;
        let mut missing_rels = Vec::new();
        if !resolved_rel.is_empty() {
            for part in resolved_rel.split('/').filter(|part| !part.is_empty()) {
                current.push(part);
                let rel_so_far = current
                    .strip_prefix(&root)
                    .unwrap_or(&current)
                    .to_string_lossy()
                    .replace('\\', "/");
                if missing {
                    missing_rels.push(rel_so_far);
                    continue;
                }
                match fs::symlink_metadata(&current) {
                    Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
                    Ok(_) => {
                        return Err(BuildError::new(format!("{path} is not a directory")));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        missing = true;
                        missing_rels.push(rel_so_far);
                    }
                    Err(e) => {
                        return Err(BuildError::new(format!("inspect WORKDIR {path}: {e}")));
                    }
                }
            }
        }
        if !missing_rels.is_empty() {
            let temp = NamedTempFile::new_in(&self.workspace_path)?;
            let tar_path = temp.path().to_path_buf();
            let mut builder = TarBuilder::new(&tar_path)?;
            for rel_entry in &missing_rels {
                builder.writer().add_empty(&crate::tarwrite::Entry {
                    path: rel_entry.clone(),
                    kind: crate::tarwrite::EntryKind::Directory,
                    mode: 0o755,
                    uid: workdir_uid,
                    gid: workdir_gid,
                    mtime: 0,
                    ..Default::default()
                })?;
            }
            let diff_id = builder.finish()?;
            self.append_tar(stage, &diff_id, File::open(&tar_path)?)?;
            drop(temp);
        }
        let produced = !missing_rels.is_empty();
        if let Some(key) = &key {
            let layer = if produced { stage.layers.last() } else { None };
            self.store.write_step(key, layer, CacheKind::Application)?;
        }
        stage.config.insert("WorkingDir".into(), json!(path));
        self.record_history(stage, "workdir", produced);
        Ok(())
    }

    fn exec_copy(
        &self,
        stage: &mut StageState,
        instruction: &Instruction,
        stages: &mut [Option<StageState>],
        plan: &Plan,
        is_add: bool,
    ) -> Result<()> {
        let vars = self.vars(stage);
        let (flags, rest) = parse_copy_flags(&instruction.args, &vars, !is_add)?;
        let exclude = IgnoreRules::from_excludes(&flags.exclude)?;
        let args = if rest.trim_start().starts_with('[') {
            dockerfile::parse_json_strings(rest.trim(), instruction.line)?
                .into_iter()
                .map(|arg| dockerfile::expand_heredoc(&arg, &vars))
                .collect::<Result<Vec<_>>>()?
        } else {
            dockerfile::expand_words(rest, &vars)?
        };
        if args.len() < 2 {
            return Err(BuildError::new(if is_add {
                "ADD requires at least one source and a destination"
            } else {
                "COPY requires at least one source and a destination"
            }));
        }
        let sources = &args[..args.len() - 1];
        let dest_raw = &args[args.len() - 1];
        if flags.checksum.is_some() && (sources.len() != 1 || !remote_add::is_http(&sources[0])) {
            return Err(BuildError::new(
                "ADD --checksum requires a single HTTP(S) source",
            ));
        }
        for source in sources {
            if source.contains("://")
                || (is_add && source.starts_with("git@") && source.contains(':'))
            {
                if !is_add {
                    return Err(BuildError::new(
                        "COPY requires local sources, use ADD for URLs",
                    ));
                }
                if !remote_add::is_http(source)
                    || source
                        .split(['#', '?'])
                        .next()
                        .is_some_and(|s| s.trim_end_matches('/').ends_with(".git"))
                {
                    return Err(BuildError::unsupported(
                        "unsupported ADD source, expected a local path or HTTP(S) file",
                    ));
                }
            }
        }
        let cwd = self.workdir(stage);
        let joined = exec::join_image_path(&cwd, dest_raw)?;
        let mut as_dir = flags.parents
            || dest_raw.ends_with('/')
            || dest_raw == "."
            || dest_raw == "./"
            || (!flags.link && joined == cwd)
            || joined == "/";
        // Inspect the real parent once, before the first projected output.
        // A sibling absent from this tree cannot resolve through a pending
        // directory. Everything else gets the complete tree first.
        let output = cfg!(target_os = "linux")
            && stage.index == plan.target
            && stage.base_count > 0
            && !flags.link
            && !is_add
            && flags.chown.is_none()
            && flags
                .from
                .as_deref()
                .and_then(|name| plan.find_stage(name))
                .and_then(|i| stages.get(i))
                .and_then(Option::as_ref)
                .is_some_and(|source| {
                    self.opts.no_cache
                        || matches!(source.outputs, Some(OutputCopies::Building { .. }))
                })
            && roka_dns::enabled();
        if output && stage.tree.is_none() {
            self.materialize_stage(stage)?;
        }
        let fresh = output && stage.fresh_child(&cwd, &joined);
        let into_workdir = !stage.pending.is_empty()
            && !flags.parents
            && joined == cwd
            && !flags.link
            && flags.chown.is_none()
            && flags.from.is_none()
            && !is_add;
        if !stage.pending.is_empty() && !fresh && !into_workdir {
            self.materialize_stage(stage)?;
        }
        // Only an earlier stage has immutable source layers. Always walk
        // local and named contexts using their current ignore rules.
        let copy_key = if !self.opts.no_cache
            && instruction.heredocs.is_empty()
            && let Some(from) = &flags.from
            && let Some(index) = plan.find_stage(from)
            && let Some(source) = stages.get(index).and_then(Option::as_ref)
            // A projected RUN has no layer of its own. Only a full content
            // match or the all-or-nothing output receipt can reuse its files.
            && source.outputs.is_none()
        {
            let mut input = json!([
                // Earlier multi-source receipts discarded repeated inputs.
                match (flags.link, sources.len() > 1) {
                    (true, true) => "copy-stage-linked-v2",
                    (false, true) => "copy-stage-v1",
                    (true, false) => "copy-stage-linked-v1",
                    (false, false) => "copy-stage-v0",
                },
                source.ancestry(),
                sources,
                joined,
                as_dir,
                flags.chown,
                flags.chmod,
            ]);
            if flags.parents {
                input = json!(["copy-parents-v1", input]);
            }
            // Keep existing keys for unfiltered stage copies. Filtered copies
            // depend on the expanded patterns in their original order.
            if !flags.exclude.is_empty() {
                input = json!(["copy-exclude-v1", input, flags.exclude]);
            }
            Some(self.filesystem_key(stage, input))
        } else {
            None
        };
        if let Some(key) = &copy_key
            && self.reuse_step(stage, key, "copy", None)?
        {
            return Ok(());
        }
        let symbolic = matches!(flags.chmod, Some(Chmod::Symbolic(_)));
        let destination =
            self.copy_destination(stage, &joined, &mut as_dir, flags.link, symbolic)?;
        let base_rel = &destination.path;
        let directory_mode = symbolic.then_some((base_rel.as_str(), destination.directory_mode));
        let (source_root, preserve_owner, source_ignore) = if let Some(from) = &flags.from {
            if let Some(index) = plan.find_stage(from) {
                let root = self.stage_root(stages, index)?;
                (root, true, None)
            } else if let Some(context) = self.named_contexts.get(from) {
                let ignore = load_context_ignore(context)?;
                (context.clone(), false, Some(ignore))
            } else {
                let reference = ImageRef::parse(from)?;
                let base = self.bases.get(&reference.canonical_name()).ok_or_else(|| {
                    BuildError::new(format!(
                        "COPY --from '{from}' refers to an image that was not prepared"
                    ))
                })?;
                let root = self
                    .extracted_base(&base.layers, plan.base_kind(&reference), Some(&reference))?
                    .path()
                    .to_owned();
                (root, true, None)
            }
        } else {
            (self.context.clone(), false, Some(self.ignore.clone()))
        };
        let owner = match &flags.chown {
            Some(raw) => Some(self.resolve_chown(stage, raw)?),
            None => None,
        };
        let modes = flags.chmod.as_ref();
        let staged_sources = (!instruction.heredocs.is_empty()
            || sources.iter().any(|source| remote_add::is_http(source)))
        .then(|| tempfile::tempdir_in(&self.workspace_path))
        .transpose()?;
        enum CopySource {
            File(copy::ExpandedSource),
            Staged(copy::ExpandedSource),
            Archive(PathBuf),
        }
        let mut copy_sources = Vec::new();
        let mut used_heredocs = vec![false; instruction.heredocs.len()];
        for (position, source) in sources.iter().enumerate() {
            if is_add && remote_add::is_http(source) {
                let dir = staged_sources.as_ref().expect("temporary source directory");
                let path = format!("download-{position}");
                let file = dir.path().join(&path);
                let unpack = flags.unpack.unwrap_or(false);
                let name = tokio::runtime::Handle::current().block_on(remote_add::download(
                    source,
                    flags.checksum.as_deref(),
                    &file,
                    as_dir && !unpack,
                ))?;
                if unpack {
                    if !unpack::is_tar_archive(&file)? {
                        return Err(BuildError::new("ADD --unpack requires a tar archive"));
                    }
                    copy_sources.push(CopySource::Archive(file));
                } else {
                    if !exclude.is_empty() {
                        return Err(BuildError::new(
                            "ADD --exclude requires a directory or archive for HTTP(S) sources",
                        ));
                    }
                    copy_sources.push(CopySource::Staged(copy::ExpandedSource {
                        path,
                        logical: name.clone().unwrap_or_default(),
                        name,
                    }));
                }
                continue;
            }
            let heredoc = instruction
                .heredocs
                .iter()
                .enumerate()
                .find(|(index, heredoc)| {
                    let unquoted: String = heredoc
                        .raw_token
                        .chars()
                        .filter(|c| !matches!(c, '\'' | '"'))
                        .collect();
                    !used_heredocs[*index] && (source == &heredoc.raw_token || source == &unquoted)
                });
            if let Some((index, heredoc)) = heredoc {
                used_heredocs[index] = true;
                if exclude.excluded(Path::new(&heredoc.marker)) {
                    continue;
                }
                let dir = staged_sources.as_ref().expect("temporary source directory");
                let content = if heredoc.expand {
                    dockerfile::expand_heredoc(&heredoc.content, &vars)?
                } else {
                    heredoc.content.clone()
                };
                // A repeated marker can have different contents at each position.
                let path = index.to_string();
                fs::write(dir.path().join(&path), content)?;
                fs::set_permissions(dir.path().join(&path), fs::Permissions::from_mode(0o644))?;
                copy_sources.push(CopySource::Staged(copy::ExpandedSource {
                    path,
                    logical: heredoc.marker.clone(),
                    name: Some(heredoc.marker.clone()),
                }));
                continue;
            }
            for mut expanded in copy::expand_source(&source_root, source, flags.from.is_some())? {
                if flags.parents {
                    expanded.name = Some(copy::preserved_path(source, &expanded.logical)?);
                }
                // Wildcards select top-level entries too. A literal directory
                // defines the root for its own descendants' patterns.
                if !flags.parents
                    && !exclude.is_empty()
                    && !expanded.logical.is_empty()
                    && exclude.excluded(Path::new(copy::filename_of(&expanded.logical)?))
                    && (source.contains(['*', '?', '['])
                        || !fs::symlink_metadata(source_root.join(&expanded.path))?.is_dir())
                {
                    continue;
                }
                let item = if is_add
                    && flags.unpack != Some(false)
                    && !source_ignore
                        .as_ref()
                        .is_some_and(|rules| rules.excluded(Path::new(&expanded.logical)))
                    && unpack::is_tar_archive(&source_root.join(&expanded.path))?
                {
                    CopySource::Archive(source_root.join(expanded.path))
                } else {
                    CopySource::File(expanded)
                };
                copy_sources.push(item);
            }
        }
        if copy_sources.len() > 1 && !as_dir {
            return Err(BuildError::new(
                "COPY with multiple sources requires a directory destination ending with '/'",
            ));
        }
        let local_copy = source_ignore.is_some() && !is_add;
        let overlapping = copy_sources.len() > 1;
        let single_local = match copy_sources.as_slice() {
            [CopySource::File(file)] if local_copy => Some(file),
            _ => None,
        };
        // A single local tree has unique paths and cannot collide with a
        // parent in an empty image. Keep only its compressed bytes until
        // RUN, a later merge or COPY --from needs to materialize the chain.
        // Only a single immutable source directory can be streamed into a
        // missing child. An adjacent local file needs its own live stat and
        // must still be read and hashed in full.
        let defer = fresh
            && matches!(copy_sources.as_slice(),[CopySource::File(file)] if fs::symlink_metadata(source_root.join(&file.path)).is_ok_and(|m|m.is_dir()));
        let sibling = into_workdir
            && single_local.is_some_and(|file| {
                let Ok(name) = copy::filename_of(&file.path) else {
                    return false;
                };
                !name.starts_with(".wh.")
                    && stage.fresh_child(&cwd, &format!("{}/{}", cwd.trim_end_matches('/'), name))
                    && fs::symlink_metadata(source_root.join(&file.path)).is_ok_and(|m| !m.is_dir())
            });
        if into_workdir && !sibling {
            self.materialize_stage(stage)?;
        }
        let direct = defer
            || flags.link
            || (single_local.is_some()
                && flags.from.is_none()
                && stage.layers.is_empty()
                && stage.tree.is_none());
        let target = CopyTarget {
            store: &self.store,
            compression: self.opts.compression,
            staging_dir: (!direct).then_some(self.workspace_path.as_path()),
        };
        let source = single_local
            .filter(|_| destination.key.is_some())
            .and_then(|file| fs::symlink_metadata(source_root.join(&file.path)).ok());
        // Globs and multiple sources have no single timestamp to predict a
        // hit. Checkpoint the final tar after applying ignore and merge rules.
        let track_prefixes = destination.key.is_some()
            && ((local_copy && (overlapping || source.as_ref().is_some_and(fs::Metadata::is_dir)))
                || flags.from.is_some());
        let local = stage.local_copy.take().filter(|copy| {
            &copy.instruction == instruction
                && copy.destination == *base_rel
                && single_local.is_some_and(|f| copy.source == f.path)
                && source.as_ref().is_some_and(fs::Metadata::is_dir)
        });
        let emit = |probe: bool| -> Result<_> {
            let mut stream = CopyWriter::new(target, probe, track_prefixes, &destination.previous)?;
            if let Some(copy) = &local {
                use std::io::Write;
                stream.write_all(&copy.bytes)?;
                return Ok(stream);
            }
            let mut builder = TarWriter::new(stream);
            let mut links = LinkTracker::for_copy(overlapping);
            let mut emitted = 0usize;
            let sparse = flags.link
                && (source_ignore
                    .as_ref()
                    .is_some_and(IgnoreRules::has_includes)
                    || exclude.has_includes());
            let mut seen = (overlapping || sparse || flags.parents).then(BTreeMap::new);
            // The first source to emit a destination owns it. Walk backwards
            // across every source kind so the last argument takes precedence.
            for item in copy_sources.iter().rev() {
                let (item_root, expanded) = match item {
                    CopySource::File(source) => (source_root.as_path(), source),
                    CopySource::Staged(source) => (
                        staged_sources
                            .as_ref()
                            .expect("temporary source directory")
                            .path(),
                        source,
                    ),
                    CopySource::Archive(path) => {
                        let extract_dir = tempfile::tempdir_in(&self.workspace_path)?;
                        fs::set_permissions(extract_dir.path(), fs::Permissions::from_mode(0o755))?;
                        unpack::extract_archive(path, extract_dir.path(), self.ids)?;
                        let mode = copy::CopyMode {
                            linked: flags.link,
                            owner,
                            mode: modes,
                            directory_mode,
                            parents: None,
                            preserve_owner: true,
                            ignore: None,
                            exclude: (!exclude.is_empty()).then_some((&exclude, "")),
                        };
                        // The next archive can reuse these inodes as soon as
                        // extract_dir drops. Only destinations span archives.
                        copy::emit_source(
                            &mut builder,
                            &mut LinkTracker::default(),
                            extract_dir.path(),
                            "",
                            "",
                            base_rel,
                            &mode,
                            self.ids,
                            &mut emitted,
                            &mut seen,
                        )?;
                        continue;
                    }
                };
                let is_staged = matches!(item, CopySource::Staged(_));
                let rel = &expanded.path;
                let source_path = item_root.join(rel);
                let meta = fs::symlink_metadata(&source_path)
                    .map_err(|e| BuildError::new(format!("inspect COPY source /{rel}: {e}")))?;
                let is_dir = meta.is_dir();
                if sibling && is_dir {
                    return Err(BuildError::new(
                        "COPY source changed to a directory while reading it",
                    ));
                }
                let dest_rel = if flags.parents
                    && let Some(name) = &expanded.name
                    && !name.is_empty()
                {
                    copy::join_dest(base_rel, name)?
                } else if is_dir || rel.is_empty() {
                    base_rel.clone()
                } else if as_dir {
                    let name = match &expanded.name {
                        Some(name) => name.clone(),
                        None => copy::filename_of(rel)?.to_string(),
                    };
                    copy::join_dest(base_rel, &name)?
                } else {
                    if base_rel.is_empty() {
                        return Err(BuildError::new(
                            "a file cannot be copied directly to the image root",
                        ));
                    }
                    base_rel.clone()
                };
                if !dest_rel.is_empty() {
                    copy::validate_image_dest(&dest_rel)?;
                } else if !is_dir {
                    return Err(BuildError::new("destination path is empty"));
                }
                let parents = expanded
                    .name
                    .as_deref()
                    .filter(|name| flags.parents && !name.is_empty());
                let exclude_root = match parents {
                    Some(name) => expanded
                        .logical
                        .strip_suffix(name)
                        .expect("logical source suffix"),
                    None => &expanded.logical,
                };
                let mode = copy::CopyMode {
                    linked: flags.link,
                    parents,
                    owner,
                    mode: modes,
                    directory_mode,
                    preserve_owner: preserve_owner && !is_staged,
                    ignore: if is_staged {
                        None
                    } else {
                        source_ignore.as_ref()
                    },
                    exclude: (!exclude.is_empty()).then_some((&exclude, exclude_root)),
                };
                copy::emit_source(
                    &mut builder,
                    &mut links,
                    item_root,
                    rel,
                    &expanded.logical,
                    &dest_rel,
                    &mode,
                    self.ids,
                    &mut emitted,
                    &mut seen,
                )?;
            }
            if emitted == 0 {
                return Err(BuildError::new(
                    "COPY failed: no source files were copied (check .dockerignore and --exclude)",
                ));
            }
            Ok(builder.finish()?)
        };
        // Prefix hits avoid staging or compressing even after a previous step
        // materialized the stage. Always hash the entire tar before reuse.
        let probe = (track_prefixes && !destination.previous.is_empty())
            || (stage.tree.is_none()
                && destination.last_used.is_some_and(|used| {
                    source
                        .as_ref()
                        .is_some_and(|meta| meta.modified().is_ok_and(|time| time <= used))
                }));
        let mut scratch = emit(probe)?;
        let diff_id = scratch.diff_id();
        let checkpoints = scratch.take_checkpoints();
        // A new tar can conflict with existing paths even if the COPY
        // destination hasn't changed. Only defer a previously validated merge.
        // Local COPY always walks the current context. A content receipt
        // covers the normalized tar (including paths, ownership and modes)
        // and its exact parents. Avoid keeping blobs for tiny file edits.
        // An unrelated edit can change a source stage's ancestry without
        // changing the selected subtree. The full content key still applies.
        let reuse = !self.opts.no_cache && scratch.cacheable();
        let compressed = reuse.then(|| {
            if flags.link {
                // The normalized tar covers all inputs, including the resolved
                // owner. It can be reused after changing the base image.
                self.opts.compression.linked_copy_key(&diff_id)
            } else {
                self.filesystem_key(stage, json!(["copy-content-v1", diff_id]))
            }
        });
        if let Some(key) = &compressed
            && let Some(layer) = self.store.cached_copy(key, &diff_id, self.opts.compression)
        {
            self.append_copy(stage, layer, defer.then_some(&joined))?;
            if let Some(key) = &copy_key {
                self.store
                    .write_step(key, stage.layers.last(), CacheKind::Application)?;
            }
            destination.remember(&self.store, stage.layers.last(), checkpoints)?;
            self.record_history(stage, if is_add { "add" } else { "copy" }, true);
            return Ok(());
        }
        let validation = (!flags.link
            && !self.opts.no_cache
            && stage.base_count > 0
            && copy_key.is_none()
            && !reuse)
            .then(|| self.filesystem_key(stage, json!(["copy-merge-v0", diff_id])));
        let validated = validation
            .as_ref()
            .is_some_and(|key| self.store.read_step(key) == Some(None));
        if !validated && !direct && !sibling {
            self.materialize_stage(stage)?;
        }
        let data = scratch.materialize(&diff_id, || emit(false))?;
        drop(staged_sources);
        match data {
            CopyData::Compressed(encoder) => {
                self.append_copy(
                    stage,
                    self.store.finish_layer(*encoder, &diff_id)?,
                    defer.then_some(&joined),
                )?;
            }
            CopyData::Tar(SpooledData::InMemory(bytes)) => {
                self.append_tar(stage, &diff_id, bytes)?
            }
            CopyData::Tar(SpooledData::OnDisk(file)) => {
                file.sync_data()?;
                self.append_spool(stage, &diff_id, file)?;
            }
        }
        for key in copy_key.iter().chain(&compressed) {
            self.store
                .write_step(key, stage.layers.last(), CacheKind::Application)?;
        }
        if !validated && let Some(key) = &validation {
            self.store.write_step(key, None, CacheKind::Application)?;
        }
        destination.remember(&self.store, stage.layers.last(), checkpoints)?;
        self.record_history(stage, if is_add { "add" } else { "copy" }, true);
        Ok(())
    }

    fn copy_destination(
        &self,
        stage: &mut StageState,
        joined: &str,
        as_dir: &mut bool,
        linked: bool,
        symbolic: bool,
    ) -> Result<CopyDestination> {
        // This receipt only certifies the absence of symlink resolution
        // and implicit directory adjustments in this exact parent tree.
        // Optional prefix hints never authorize skipping source reads.
        // The hint omits existing directory permissions, which symbolic
        // --chmod preserves when merging into a destination.
        let key = (!self.opts.no_cache && (linked || !symbolic)).then(|| {
            if linked {
                self.opts
                    .compression
                    .cache_key(&json!(["copy-linked-dest-v1", joined, *as_dir]))
            } else {
                self.filesystem_key(stage, json!(["copy-dest-v0", joined, *as_dir]))
            }
        });
        let rel = joined.trim_start_matches('/');
        if let Some(key) = &key
            && let Some((used, previous)) = self.store.read_copy_destination(key)
        {
            return Ok(CopyDestination {
                path: rel.to_owned(),
                directory_mode: 0o755,
                key: Some(key.clone()),
                last_used: Some(used),
                previous,
            });
        }
        // join_image_path has already normalized the destination. In an
        // empty image only / is a directory and there are no links to follow.
        // A linked copy also has an empty destination, even when earlier
        // instructions have already materialized the stage.
        if linked || (stage.layers.is_empty() && stage.tree.is_none()) {
            return Ok(CopyDestination {
                path: rel.to_owned(),
                directory_mode: 0o755,
                key,
                last_used: None,
                previous: Vec::new(),
            });
        }
        if stage.tree.is_none() {
            self.materialize_stage(stage)?;
        }
        let root = &stage.tree.as_ref().expect("materialized").root;
        let resolved = copy::resolve_path_below(root, rel, true, true)?.unwrap_or_default();
        let was_dir = *as_dir;
        let directory_mode = match fs::symlink_metadata(root.join(&resolved)) {
            Ok(meta) if meta.is_dir() => {
                *as_dir = true;
                meta.permissions().mode() & 0o7777
            }
            Ok(_) => 0o755,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0o755,
            Err(e) => return Err(e.into()),
        };
        Ok(CopyDestination {
            key: key.filter(|_| was_dir == *as_dir && resolved == rel),
            path: resolved,
            directory_mode,
            last_used: None,
            previous: Vec::new(),
        })
    }

    fn resolve_chown(&self, stage: &mut StageState, raw: &str) -> Result<(u64, u64)> {
        let (user, group) = match raw.split_once(':') {
            Some((user, group)) => (user, Some(group)),
            None => (raw, None),
        };
        let numeric = |value: &str| -> Option<u64> {
            if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
                value.parse::<u64>().ok().filter(|n| *n <= 4_294_967_294)
            } else {
                None
            }
        };
        let user_id = numeric(user);
        let group_id = group.and_then(numeric);
        if group == Some("") {
            return Err(BuildError::new("empty group in --chown"));
        }
        if let Some(uid) = user_id {
            let gid = match group {
                Some(group) => match group_id {
                    Some(gid) => gid,
                    None if group == "root" => 0,
                    None => {
                        self.materialize_stage(stage)?;
                        let root = stage.tree.as_ref().expect("materialized").root.clone();
                        lookup_group(&root, group)?.ok_or_else(|| {
                            BuildError::new(format!("unknown group '{group}' in --chown"))
                        })?
                    }
                },
                None => uid,
            };
            return Ok((uid, gid));
        }
        self.materialize_stage(stage)?;
        let root = stage.tree.as_ref().expect("materialized").root.clone();
        let passwd = read_image_text(&root, "etc/passwd").unwrap_or_default();
        let mut found: Option<(u64, u64)> = None;
        for line in passwd.lines() {
            let cols: Vec<&str> = line.split(':').collect();
            if cols.len() >= 4 && cols[0] == user {
                let uid: u64 = cols[2]
                    .parse()
                    .map_err(|_| BuildError::new("invalid uid in /etc/passwd"))?;
                let gid: u64 = cols[3]
                    .parse()
                    .map_err(|_| BuildError::new("invalid gid in /etc/passwd"))?;
                found = Some((uid, gid));
                break;
            }
        }
        if found.is_none() && user == "root" {
            found = Some((0, 0));
        }
        let (uid, default_gid) =
            found.ok_or_else(|| BuildError::new(format!("unknown user '{user}' in --chown")))?;
        let gid = match group {
            None => default_gid,
            Some(group) => {
                if let Some(gid) = group_id {
                    gid
                } else if let Some(gid) = lookup_group(&root, group)? {
                    gid
                } else if group == "root" {
                    0
                } else {
                    return Err(BuildError::new(format!(
                        "unknown group '{group}' in --chown"
                    )));
                }
            }
        };
        Ok((uid, gid))
    }

    fn extracted_base(
        &self,
        layers: &[Layer],
        kind: CacheKind,
        source: Option<&ImageRef>,
    ) -> Result<ExtractedBase> {
        if let (Some(deferred), Some(source)) = (&self.deferred, source) {
            if self.opts.remote_only && !layers.is_empty() {
                return Err(BuildError::new(format!(
                    "--remote-only cannot read files from {source}. Use COPY --link with a local source for independent files or disable --remote-only"
                )));
            }
            deferred
                .runtime
                .block_on(deferred.registry.ensure_layers(source, layers))?;
        }
        let key = Store::json_cache_key(&json!([
            "lower-v0",
            self.ids.uids,
            self.ids.gids,
            layers.iter().map(|l| &l.digest).collect::<Vec<_>>(),
        ]));
        let lower = self.store.lower_path(&key);
        let _lock = self.store.lock_entry("lower", &key)?;
        self.store.pin(&lower)?;
        if lower.is_dir() {
            self.store.touch_lower_usage(&key, kind, None);
        } else {
            let started = std::time::Instant::now();
            let temp = tempfile::tempdir_in(&self.workspace_path)?;
            fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o755))?;
            for layer in layers {
                unpack::unpack_blob(&self.store, layer, temp.path(), self.ids, false)?;
            }
            trace(format!(
                "extracted base {} in {:?}",
                &key[..12],
                started.elapsed()
            ));
            if !self.store.publish_lower(&key, kind, temp.path())? {
                return Ok(ExtractedBase::Private(temp.keep()));
            }
        }
        Ok(ExtractedBase::Shared(lower))
    }

    fn stage_root(&self, stages: &mut [Option<StageState>], index: usize) -> Result<PathBuf> {
        let source = stages
            .get_mut(index)
            .and_then(Option::as_mut)
            .ok_or_else(|| BuildError::new(format!("source stage {index} was not built")))?;
        self.materialize_stage(source)?;
        Ok(source.tree.as_ref().expect("materialized").root.clone())
    }

    fn materialize_stage(&self, stage: &mut StageState) -> Result<()> {
        if let Some(tree) = &mut stage.tree {
            for (i, _) in stage.pending.drain(..) {
                tree.snapshot = None;
                unpack::unpack_blob(&self.store, &stage.layers[i], &tree.root, self.ids, false)?;
            }
            return Ok(());
        }
        let dir = self
            .workspace_path
            .join(format!("stage-{}-plain", stage.index));
        let (tree, applied) = if stage.base_count == 0 {
            fs::create_dir(&dir)?;
            (StageTree::plain(dir), 0)
        } else {
            let base = self.extracted_base(
                &stage.layers[..stage.base_count],
                stage.base_kind,
                stage.base_reference.as_ref(),
            )?;
            match base {
                ExtractedBase::Private(path) => (StageTree::plain(path), stage.base_count),
                ExtractedBase::Shared(lower) => {
                    #[cfg(target_os = "linux")]
                    if self.overlay
                        && !self.opts.no_cache
                        && self.deferred.is_none()
                        && stage.reusable_prefix == stage.layers.len()
                        && roka_dns::enabled()
                        && !self
                            .workspace_path
                            .to_string_lossy()
                            .contains([',', ':', '\\'])
                        && let Some(tree) = self.dependency_tree(stage, &lower)?
                    {
                        stage.tree = Some(tree);
                        return Ok(());
                    }
                    let tree = self.writable_base(stage.index, &lower, &dir)?;
                    match tree {
                        Some(tree) => (tree, stage.base_count),
                        None => {
                            // Plain extraction works even on minimal hosts without GNU cp.
                            fs::create_dir(&dir)?;
                            (StageTree::plain(dir), 0)
                        }
                    }
                }
            }
        };
        for layer in &stage.layers[applied..] {
            unpack::unpack_blob(&self.store, layer, &tree.root, self.ids, false)?;
        }
        stage.tree = Some(tree);
        Ok(())
    }

    // Only replay authenticated local layers here. No RUN has a writable
    // mount of the cached tree. Keep the changes separate from the base,
    // then stack both as read-only lowers beneath a fresh writable upper.
    #[cfg(target_os = "linux")]
    fn dependency_tree(&self, stage: &StageState, lower: &Path) -> Result<Option<StageTree>> {
        let key = Store::json_cache_key(&json!([
            "overlay-delta-v2",
            self.ids.uids,
            self.ids.gids,
            stage.base_count,
            stage.layers.iter().map(|l| &l.digest).collect::<Vec<_>>(),
        ]));
        let delta = self.store.lower_path(&key);
        let _lock = self.store.lock_entry("lower", &key)?;
        self.store.pin(&delta)?;
        let groups = if delta.is_dir() {
            let Some((_, groups)) = self.store.inspect_delta(&delta) else {
                return Ok(None);
            };
            self.store
                .touch_lower_usage(&key, CacheKind::Application, None);
            groups
        } else {
            let base = self
                .workspace_path
                .join(format!("stage-{}-replay", stage.index));
            let Some(mut tree) = StageTree::overlay(&base, lower, None)? else {
                return Ok(None);
            };
            for layer in &stage.layers[stage.base_count..] {
                unpack::unpack_blob(&self.store, layer, &tree.root, self.ids, false)?;
            }
            let upper = base.join("upper");
            let Some((bytes, groups)) = self.store.inspect_delta(&upper) else {
                return Ok(Some(tree));
            };
            let Ok(path) = CString::new(tree.root.as_os_str().as_bytes()) else {
                return Ok(Some(tree));
            };
            // A lazy detach is insufficient when publishing a new lower.
            if unsafe { libc::umount2(path.as_ptr(), 0) } != 0 {
                return Ok(Some(tree));
            }
            tree.mount = None;
            if self.store.publish_delta(&key, &upper, bytes).is_err() {
                return Ok(None);
            }
            trace("sealed dependency changes");
            groups
        };
        let base = self
            .workspace_path
            .join(format!("stage-{}-stack", stage.index));
        let Some(tree) = StageTree::overlay(&base, lower, Some(&delta))? else {
            return Ok(None);
        };
        if restore_links(&tree.root, &groups).is_err() {
            return Ok(None);
        }
        trace("mounted cached dependencies");
        Ok(Some(tree))
    }

    fn writable_base(&self, index: usize, lower: &Path, dir: &Path) -> Result<Option<StageTree>> {
        #[cfg(target_os = "linux")]
        {
            if self.overlay
                && !self
                    .workspace_path
                    .to_string_lossy()
                    .contains([',', ':', '\\'])
            {
                let base = self.workspace_path.join(format!("stage-{index}-overlay"));
                if let Some(tree) = StageTree::overlay(&base, lower, None)? {
                    trace("mounted cached base");
                    return Ok(Some(tree));
                }
            }
            // Nested containers often cannot host an overlay upper. Preserve
            // metadata and links *within* the image, never link writable files
            // back to the cache. GNU cp tries CoW first, then a disk copy.
            let started = std::time::Instant::now();
            let result = std::process::Command::new("/bin/cp")
                .args(["--archive", "--preserve=xattr", "--reflink=auto", "--"])
                .arg(lower)
                .arg(dir)
                .stderr(std::process::Stdio::null())
                .status();
            if result.is_ok_and(|s| s.success()) {
                trace(format!("copied cached base in {:?}", started.elapsed()));
                return Ok(Some(StageTree::plain(dir.to_owned())));
            }
            if dir.exists() {
                fs::remove_dir_all(dir)?;
            }
        }
        Ok(None)
    }

    // A spilled COPY already has an immutable, seekable tar. Overlap the
    // private merge with compression, and commit only after both succeed.
    fn append_spool(&self, stage: &mut StageState, diff_id: &str, file: File) -> Result<()> {
        #[cfg(target_os = "linux")]
        if let Some(tree) = &stage.tree
            && roka_dns::enabled()
        {
            use std::io::Seek;
            let mut source = &file;
            source.rewind()?;
            let reader = TarReader {
                file: &file,
                offset: 0,
            };
            let root = &tree.root;
            let ids = self.ids;
            let layer = std::thread::scope(|scope| -> Result<Option<Layer>> {
                let Ok(worker) = std::thread::Builder::new()
                    .spawn_scoped(scope, move || unpack::unpack_raw_tar(reader, root, ids))
                else {
                    return Ok(None);
                };
                let result = self.store.store_layer_from_reader(
                    std::io::BufReader::with_capacity(128 * 1024, source),
                    diff_id,
                    self.opts.compression,
                );
                let merged = worker.join();
                // Keep compression errors first, as in the serial path.
                let layer = result?;
                merged.map_err(|_| BuildError::new("COPY merge panicked"))??;
                Ok(Some(layer))
            })?;
            if let Some(layer) = layer {
                stage.layers.push(layer);
                return Ok(());
            }
        }
        self.append_tar(stage, diff_id, file)
    }

    fn append_tar(
        &self,
        stage: &mut StageState,
        diff_id: &str,
        mut tar: impl std::io::Read + std::io::Seek,
    ) -> Result<()> {
        tar.rewind()?;
        let layer = self
            .store
            .store_layer_from_reader(&mut tar, diff_id, self.opts.compression)?;
        if let Some(tree) = &stage.tree {
            tar.rewind()?;
            unpack::unpack_raw_tar(tar, &tree.root, self.ids)?;
        }
        stage.layers.push(layer);
        Ok(())
    }

    fn append_copy(
        &self,
        stage: &mut StageState,
        layer: Layer,
        missing: Option<&str>,
    ) -> Result<()> {
        if let Some(path) = missing {
            stage.pending.push((stage.layers.len(), path.to_owned()));
            stage.layers.push(layer);
            trace("kept independent output compressed");
            return Ok(());
        }
        self.append_cached(stage, layer)
    }

    fn append_cached(&self, stage: &mut StageState, layer: Layer) -> Result<()> {
        if let Some(tree) = &mut stage.tree {
            tree.snapshot = None;
            unpack::unpack_blob(&self.store, &layer, &tree.root, self.ids, false)?;
        }
        stage.layers.push(layer);
        Ok(())
    }

    fn exec_run(
        &self,
        stage: &mut StageState,
        instruction: &Instruction,
        stages: &mut [Option<StageState>],
        plan: &Plan,
    ) -> Result<()> {
        let vars = self.vars(stage);
        let parsed = parse_run_prefix(&instruction.args, &vars)?;
        let body = parsed.body.trim();
        if body.is_empty() {
            return Err(BuildError::new("RUN requires a command"));
        }
        let shell = stage
            .config
            .get("Shell")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .filter(|shell| !shell.is_empty())
            .unwrap_or_else(|| vec!["/bin/sh".into(), "-c".into()]);
        let argv = if !instruction.heredocs.is_empty()
            && instruction.heredocs.len() == 1
            && body == instruction.heredocs[0].raw_token
        {
            let script = instruction.heredocs[0].content.clone();
            let shebang = script
                .lines()
                .next()
                .and_then(|line| line.strip_prefix("#!"))
                .map(str::trim)
                .filter(|line| !line.is_empty());
            let mut command = if let Some(shebang) = shebang {
                let mut parts: Vec<String> =
                    shebang.split_whitespace().map(str::to_string).collect();
                parts.push("-c".into());
                parts
            } else {
                shell
            };
            command.push(script);
            command
        } else if !instruction.heredocs.is_empty() {
            let mut script = body.to_string();
            for heredoc in &instruction.heredocs {
                script.push('\n');
                script.push_str(&heredoc.content);
                if !heredoc.content.ends_with('\n') {
                    script.push('\n');
                }
                script.push_str(&heredoc.marker);
                script.push('\n');
            }
            let mut command = shell;
            command.push(script);
            command
        } else if body.starts_with('[') {
            let values = dockerfile::parse_json_strings(body, instruction.line)?;
            if values.is_empty() {
                return Err(BuildError::new("RUN JSON array cannot be empty"));
            }
            values
        } else {
            let mut command = shell;
            command.push(body.to_string());
            command
        };
        let cwd = self.workdir(stage);
        let user_setting = stage
            .config
            .get("User")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        let offline = match parsed.network {
            Some(false) if self.opts.network == NetworkMode::Default => false,
            _ => self.opts.network == NetworkMode::None || parsed.network == Some(true),
        };
        let mounts = self.parse_run_mounts(&parsed.mounts, stage, plan)?;
        // Resolve once so the command sees exactly the inputs we hashed.
        // Inject secret environment values only after the cache lookup.
        let mut secrets = BTreeMap::new();
        let mut mount_key = Vec::new();
        let mut cacheable = !self.opts.no_cache;
        for mount in &mounts {
            let key = mount.cache_key(stages)?;
            match &mount.kind {
                RunMountKind::Secret { id, required, .. }
                | RunMountKind::SecretEnv { id, required } => {
                    if !secrets.contains_key(id)
                        && let Some(bytes) = self.read_secret(id, *required)?
                    {
                        secrets.insert(id.clone(), bytes);
                    }
                    let digest = secrets.get(id).map(|bytes| crate::store::sha256_hex(bytes));
                    mount_key.push(json!([key, digest]));
                }
                _ => {
                    mount_key.push(key);
                    if matches!(
                        mount.kind,
                        RunMountKind::BindContext { .. } | RunMountKind::BindNamedContext { .. }
                    ) {
                        cacheable = false;
                    }
                }
            }
        }
        let cache_env = self.env_for_run(stage, None, false);
        let cache_key = cacheable.then(|| {
            let input = json!([
                "run-v0",
                plan.platform.to_string(),
                self.ids.uids,
                self.ids.gids,
                stage.ancestry(),
                argv,
                cache_env,
                cwd,
                offline,
                user_setting,
                mount_key,
            ]);
            self.opts.compression.cache_key(&input)
        });
        let kind = if instruction.dependency_step {
            CacheKind::Dependencies
        } else {
            CacheKind::Application
        };
        // Recheck the receipt after acquiring the lock. A concurrent build
        // may have completed the same step while we waited.
        let mut run_lock = cache_key
            .as_deref()
            .map(|key| self.store.lock_entry("run", key))
            .transpose()?;
        if let Some(key) = &cache_key
            && self.reuse_step(
                stage,
                key,
                "run",
                plan.stages[stage.index]
                    .instructions
                    .windows(2)
                    .find(|w| &w[0] == instruction && w[1].keyword == "copy")
                    .map(|w| &w[1]),
            )?
        {
            return Ok(());
        }

        if let Some(key) = &cache_key
            && (stage.output_parent.is_some()
                || matches!(plan.stages[plan.target].base, BaseSpec::Scratch))
            && let Some(copies) = plan.output_copies(stage.index, instruction)
            && let Some(lock) = run_lock.take()
        {
            let key = match &stage.output_parent {
                Some(parent) => {
                    Store::json_cache_key(&json!(["run-outputs-v2", key, parent, copies]))
                }
                None => Store::json_cache_key(&json!(["run-outputs-v1", key, copies])),
            };
            if let Some(layers) = self.store.read_outputs(&key)
                && layers.len() == copies.len()
                && layers.iter().all(|layer| {
                    layer.media_type == self.opts.compression.media_type()
                        && layer.diff_id_hex().is_ok()
                        && self.store.verify_blob(layer)
                })
            {
                stage.outputs = Some(OutputCopies::Cached(layers));
                return Ok(());
            }
            stage.outputs = Some(OutputCopies::Building {
                key,
                count: copies.len(),
                _lock: lock,
            });
        }
        self.materialize_stage(stage)?;
        let run_user = self.resolve_run_user(stage, &user_setting)?;
        let mut env = self.env_for_run(stage, run_user.as_ref(), true);
        let tree_root = stage.tree.as_ref().expect("materialized").root.clone();
        let (mount_specs, keeps) = self.build_run_mounts(&mounts, stages, &secrets, &mut env)?;
        let capture = if self.opts.capture_output {
            Some(tempfile::NamedTempFile::new_in(&self.workspace_path)?)
        } else {
            None
        };
        let snap_started = std::time::Instant::now();
        // File-only consumers read the live tree. When caching is disabled
        // or the copies themselves are the cache entry, no consumer needs
        // a layer containing the entire compiler cache and build directory.
        let before =
            if stage.outputs.is_some() || (self.opts.no_cache && !plan.needs_layers(stage.index)) {
                None
            } else {
                Some(
                    match stage.tree.as_mut().expect("materialized").snapshot.take() {
                        Some(previous) => previous,
                        None => layer::snapshot(&tree_root)?,
                    },
                )
            };
        trace(format!("snapshot before {:?}", snap_started.elapsed()));
        let run_started = std::time::Instant::now();
        let timeout = (self.opts.run_timeout_secs != 0)
            .then(|| std::time::Duration::from_secs(self.opts.run_timeout_secs));
        let step = exec::RunStep {
            cancelled: &self.cancelled,
            root: &tree_root,
            cwd: &cwd,
            argv: &argv,
            env: &env,
            offline,
            mounts: &mount_specs,
            user: run_user,
            capture_path: capture.as_ref().map(|file| file.path()),
            timeout,
        };
        // Wait for the output receipt miss before starting any admission.
        // The worker cannot outlive the command or its pinned inputs.
        let result = if stage.outputs.is_some()
            && let Some(prefix) = stage.runtime_prefix.take()
        {
            std::thread::scope(|scope| {
                let _worker = std::thread::Builder::new().spawn_scoped(scope, move || {
                    (prefix.prepare)(&prefix.image, &prefix.cwd, false)
                });
                exec::run_isolated_as(step)
            })
        } else {
            exec::run_isolated_as(step)
        };
        trace(format!("run command {:?}", run_started.elapsed()));
        drop(keeps);
        if let Err(error) = result {
            let mut message = error.to_string();
            if let Some(capture) = &capture
                && let Ok(tail) = output_tail(capture.as_file())
                && !tail.is_empty()
            {
                message.push_str("\n--- RUN output ---\n");
                message.push_str(&tail);
            }
            return Err(BuildError::new(format!(
                "{message} (command: {})",
                command_preview(&argv)
            )));
        }
        let Some(before) = before else {
            return Ok(());
        };
        let snap_started = std::time::Instant::now();
        let after = layer::snapshot(&tree_root)?;
        trace(format!("snapshot after {:?}", snap_started.elapsed()));
        let temp = NamedTempFile::new_in(&self.workspace_path)?;
        let tar_path = temp.path().to_path_buf();
        let delta_started = std::time::Instant::now();
        let delta = layer::write_delta(&tree_root, &before, &after, &tar_path, self.ids)?;
        drop(before);
        stage.tree.as_mut().expect("materialized").snapshot = Some(after);
        trace(format!("write delta {:?}", delta_started.elapsed()));
        if let Some(diff_id) = delta {
            let store_started = std::time::Instant::now();
            let layer = self.store.store_layer_from_tar_with_compression(
                &tar_path,
                &diff_id,
                self.opts.compression,
            )?;
            trace(format!("store delta layer {:?}", store_started.elapsed()));
            stage.layers.push(layer.clone());
            if let Some(key) = &cache_key {
                self.store.write_step(key, Some(&layer), kind)?;
            }
            self.record_history(stage, "run", true);
        } else {
            if let Some(key) = &cache_key {
                self.store.write_step(key, None, kind)?;
            }
            self.record_history(stage, "run", false);
        }
        drop(temp);
        Ok(())
    }

    fn resolve_run_user(&self, stage: &StageState, raw: &str) -> Result<Option<exec::RunUser>> {
        self.resolve_run_user_inner(stage, raw, true)
    }

    fn resolve_run_user_unmapped(
        &self,
        stage: &StageState,
        raw: &str,
    ) -> Result<Option<exec::RunUser>> {
        self.resolve_run_user_inner(stage, raw, false)
    }

    fn resolve_run_user_inner(
        &self,
        stage: &StageState,
        raw: &str,
        require_mapping: bool,
    ) -> Result<Option<exec::RunUser>> {
        let raw = raw.trim();
        if raw.is_empty()
            || matches!(
                raw,
                "0" | "0:0" | "root" | "root:root" | "0:root" | "root:0"
            )
        {
            return Ok(None);
        }
        let (user, group) = match raw.split_once(':') {
            Some((user, group)) => (user, Some(group)),
            None => (raw, None),
        };
        if user.is_empty() || group == Some("") {
            return Err(BuildError::new(format!("invalid RUN user '{raw}'")));
        }
        let numeric = |value: &str| -> Option<u64> {
            if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
                value.parse::<u64>().ok().filter(|n| *n <= 4_294_967_294)
            } else {
                None
            }
        };
        let root = &stage
            .tree
            .as_ref()
            .expect("materialized before user resolution")
            .root;
        let passwd = read_image_text(root, "etc/passwd").unwrap_or_default();
        let mut passwd_name: Option<String> = None;
        let mut passwd_home: Option<String> = None;
        let (uid, default_gid) = if let Some(uid) = numeric(user) {
            let mut gid = 0u64;
            for line in passwd.lines() {
                let cols: Vec<&str> = line.split(':').collect();
                if cols.len() >= 4 && cols[2].parse::<u64>().ok() == Some(uid) {
                    if let Ok(found) = cols[3].parse::<u64>() {
                        gid = found;
                    }
                    passwd_name = Some(cols[0].to_string());
                    if let Some(home) = cols.get(5).filter(|home| home.starts_with('/')) {
                        passwd_home = Some((*home).to_string());
                    }
                    break;
                }
            }
            (uid, gid)
        } else if user == "root" {
            passwd_name = Some("root".to_string());
            for line in passwd.lines() {
                let cols: Vec<&str> = line.split(':').collect();
                if cols.len() >= 4 && cols[0] == "root" {
                    if let Some(home) = cols.get(5).filter(|home| home.starts_with('/')) {
                        passwd_home = Some((*home).to_string());
                    }
                    break;
                }
            }
            (0, 0)
        } else {
            let mut found = None;
            for line in passwd.lines() {
                let cols: Vec<&str> = line.split(':').collect();
                if cols.len() >= 4 && cols[0] == user {
                    let uid: u64 = cols[2]
                        .parse()
                        .map_err(|_| BuildError::new("invalid uid in /etc/passwd"))?;
                    let gid: u64 = cols[3]
                        .parse()
                        .map_err(|_| BuildError::new("invalid gid in /etc/passwd"))?;
                    passwd_name = Some(user.to_string());
                    if let Some(home) = cols.get(5).filter(|home| home.starts_with('/')) {
                        passwd_home = Some((*home).to_string());
                    }
                    found = Some((uid, gid));
                    break;
                }
            }
            found.ok_or_else(|| {
                BuildError::new(format!("unknown RUN user '{user}' in /etc/passwd"))
            })?
        };
        let gid = match group {
            None => default_gid,
            Some(group) => {
                if let Some(gid) = numeric(group) {
                    gid
                } else if group == "root" {
                    0
                } else {
                    lookup_group(root, group)?.ok_or_else(|| {
                        BuildError::new(format!("unknown RUN group '{group}' in /etc/group"))
                    })?
                }
            }
        };
        if uid > 4_294_967_294 || gid > 4_294_967_294 {
            return Err(BuildError::new(format!("invalid RUN user IDs in '{raw}'")));
        }
        if require_mapping && (uid >= self.ids.uids || gid >= self.ids.gids) {
            return Err(BuildError::new(format!(
                "RUN as '{raw}' needs mapped IDs (uid {uid}, gid {gid}) in the build user namespace; configure subordinate UID/GID ranges"
            )));
        }
        let mut supplementary_gids = Vec::new();
        if group.is_none()
            && let Some(username) = &passwd_name
            && let Some(groups) = read_image_text(root, "etc/group")
        {
            for line in groups.lines() {
                let cols: Vec<&str> = line.split(':').collect();
                if cols.len() >= 4
                    && let Ok(group_id) = cols[2].parse::<u64>()
                    && group_id != gid
                    && cols[3].split(',').any(|member| member == username)
                {
                    if group_id > 4_294_967_294 {
                        continue;
                    }
                    if require_mapping && group_id >= self.ids.gids {
                        return Err(BuildError::new(format!(
                            "RUN as '{raw}' supplementary group {group_id} is outside the mapped GID range; configure subordinate GID ranges"
                        )));
                    }
                    let gid = group_id as u32;
                    if !supplementary_gids.contains(&gid) {
                        supplementary_gids.push(gid);
                    }
                }
            }
        }
        Ok(Some(exec::RunUser {
            uid: uid as u32,
            gid: gid as u32,
            supplementary_gids,
            home: passwd_home,
        }))
    }

    fn read_secret(&self, id: &str, required: bool) -> Result<Option<Vec<u8>>> {
        use std::io::Read;
        const LIMIT: u64 = 16 * 1024 * 1024;
        let Some(path) = self.opts.secrets.get(id) else {
            return if required {
                Err(BuildError::new(format!(
                    "required build secret '{id}' was not provided"
                )))
            } else {
                Ok(None)
            };
        };
        let file = match File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && !required => return Ok(None),
            Err(e) => return Err(BuildError::new(format!("read build secret '{id}': {e}"))),
        };
        let mut bytes = Vec::new();
        file.take(LIMIT + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > LIMIT {
            return Err(BuildError::new(format!(
                "build secret '{id}' exceeds 16 MiB"
            )));
        }
        Ok(Some(bytes))
    }

    fn parse_run_mounts(
        &self,
        mounts: &[BTreeMap<String, String>],
        stage: &StageState,
        plan: &Plan,
    ) -> Result<Vec<RunMount>> {
        let mut out: Vec<RunMount> = Vec::new();
        let mut seen_targets: BTreeSet<String> = BTreeSet::new();
        let mut seen_env = BTreeSet::new();
        let mut reserve_target = |target_raw: &str| -> Result<String> {
            if !target_raw.starts_with('/') {
                return Err(BuildError::new(format!(
                    "RUN --mount target must be absolute: '{target_raw}'"
                )));
            }
            let target = exec::normalize_image_path(target_raw)?;
            if target == "/"
                || target == "/proc"
                || target.starts_with("/proc/")
                || target == "/dev"
                || target.starts_with("/dev/")
                || target == "/etc/hosts"
                || target == "/etc/resolv.conf"
            {
                return Err(BuildError::new(format!(
                    "RUN --mount target '{target}' is reserved"
                )));
            }
            if !seen_targets.insert(target.clone()) {
                return Err(BuildError::new(format!(
                    "duplicate RUN --mount target '{target}'"
                )));
            }
            Ok(target)
        };
        for options in mounts {
            let kind = options.get("type").map(String::as_str).unwrap_or("bind");
            if kind == "ssh" {
                return Err(BuildError::unsupported(
                    "RUN --mount=type=ssh requires BuildKit",
                ));
            }
            let parse_id = |key: &str| -> Result<Option<u32>> {
                let Some(raw) = options.get(key) else {
                    return Ok(None);
                };
                let value = raw
                    .parse::<u32>()
                    .ok()
                    .filter(|v| *v != u32::MAX)
                    .ok_or_else(|| {
                        BuildError::new(format!("invalid {kind} mount {key} '{raw}'"))
                    })?;
                Ok(Some(value))
            };
            if kind == "secret" {
                if options.contains_key("id") && options.contains_key("source") {
                    return Err(BuildError::new(
                        "secret mounts cannot specify both id and source",
                    ));
                }
                for key in options.keys() {
                    if !matches!(
                        key.as_str(),
                        "type"
                            | "id"
                            | "source"
                            | "target"
                            | "env"
                            | "required"
                            | "mode"
                            | "uid"
                            | "gid"
                            | "readonly"
                    ) {
                        return Err(BuildError::new(format!(
                            "invalid secret mount option '{key}'"
                        )));
                    }
                }
                let id = options
                    .get("id")
                    .or_else(|| options.get("source"))
                    .map(String::as_str)
                    .or_else(|| Path::new(options.get("target")?).file_name()?.to_str())
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| BuildError::new("secret mounts require id, source or target"))?;
                if matches!(id, "." | "..") || id.contains(['/', '\0']) {
                    return Err(BuildError::new(format!("invalid secret id '{id}'")));
                }
                let required = options
                    .get("required")
                    .map_or(Ok(false), |v| parse_bool(v))?;
                let mode = options
                    .get("mode")
                    .map_or(Ok(0o400), |v| parse_octal_mode(v))?;
                let uid = parse_id("uid")?.unwrap_or(0);
                let gid = parse_id("gid")?.unwrap_or(0);
                if let Some(env) = options.get("env") {
                    validate_key(env)?;
                    if !seen_env.insert(env) {
                        return Err(BuildError::new(format!(
                            "duplicate RUN secret environment variable '{env}'"
                        )));
                    }
                    out.push(RunMount {
                        target: env.clone(),
                        kind: RunMountKind::SecretEnv {
                            id: id.to_owned(),
                            required,
                        },
                    });
                    // An env-only secret has no implicit file mount.
                    if !options.contains_key("target") {
                        continue;
                    }
                }
                let target = options
                    .get("target")
                    .cloned()
                    .unwrap_or_else(|| format!("/run/secrets/{id}"));
                out.push(RunMount {
                    target: reserve_target(&target)?,
                    kind: RunMountKind::Secret {
                        id: id.to_owned(),
                        required,
                        mode,
                        uid,
                        gid,
                    },
                });
                continue;
            }
            let target = reserve_target(
                options
                    .get("target")
                    .ok_or_else(|| BuildError::new("RUN --mount requires target"))?,
            )?;
            let mount = match kind {
                "cache" => {
                    if options.contains_key("from") || options.contains_key("source") {
                        return Err(BuildError::unsupported(
                            "cache mounts cannot specify from or source",
                        ));
                    }
                    let id = options
                        .get("id")
                        .cloned()
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| format!("target:{target}"));
                    let sharing = match options.get("sharing").map(String::as_str) {
                        None | Some("shared") => Sharing::Shared,
                        Some("locked") => Sharing::Locked,
                        Some("private") => Sharing::Private,
                        Some(other) => {
                            return Err(BuildError::new(format!(
                                "unknown cache sharing mode '{other}'"
                            )));
                        }
                    };
                    let read_only = options
                        .get("readonly")
                        .map_or(Ok(false), |v| parse_bool(v))?;
                    let mode = match options.get("mode") {
                        Some(value) => parse_octal_mode(value)?,
                        None => 0o755,
                    };
                    let uid = parse_id("uid")?;
                    let gid = parse_id("gid")?;
                    RunMount {
                        target,
                        kind: RunMountKind::Cache {
                            id,
                            sharing,
                            read_only,
                            mode,
                            uid,
                            gid,
                        },
                    }
                }
                "bind" => {
                    let read_only = options
                        .get("readonly")
                        .map_or(Ok(true), |v| parse_bool(v))?;
                    let source = options.get("source").cloned().unwrap_or_default();
                    match options.get("from") {
                        Some(from) if from != "context" => match plan.find_stage(from) {
                            Some(stage_index) => {
                                if stage_index >= stage.index {
                                    return Err(BuildError::new(format!(
                                        "RUN --mount from={from} must refer to an earlier build stage"
                                    )));
                                }
                                RunMount {
                                    target,
                                    kind: RunMountKind::BindStage {
                                        stage: stage_index,
                                        source: strip_leading_slash(&source),
                                        read_only,
                                    },
                                }
                            }
                            None if self.named_contexts.contains_key(from) => RunMount {
                                target,
                                kind: RunMountKind::BindNamedContext {
                                    name: from.clone(),
                                    source: strip_leading_slash(&source),
                                    read_only,
                                },
                            },
                            None => {
                                return Err(BuildError::new(format!(
                                    "RUN --mount from='{from}' is not an earlier stage or named context"
                                )));
                            }
                        },
                        _ => RunMount {
                            target,
                            kind: RunMountKind::BindContext {
                                source: source.to_string(),
                                read_only,
                            },
                        },
                    }
                }
                "tmpfs" => {
                    for key in options.keys() {
                        if !matches!(key.as_str(), "type" | "target" | "size") {
                            return Err(BuildError::unsupported(format!(
                                "unsupported tmpfs mount option '{key}'"
                            )));
                        }
                    }
                    RunMount {
                        target,
                        kind: RunMountKind::Tmpfs {
                            size: options
                                .get("size")
                                .map(|v| parse_tmpfs_size(v))
                                .transpose()?,
                        },
                    }
                }
                other => {
                    return Err(BuildError::new(format!(
                        "unknown RUN --mount type '{other}'"
                    )));
                }
            };
            out.push(mount);
        }
        Ok(out)
    }

    fn prepare_bind_mount(
        &self,
        root: &Path,
        source: &str,
        read_only: bool,
        filter: Option<&IgnoreRules>,
        keeps: &mut RunKeeps,
    ) -> Result<(PathBuf, bool)> {
        let filter_active = filter.is_some_and(|rules| !rules.is_empty());
        if !filter_active && read_only {
            return resolve_bind_source(root, source);
        }
        let temp = tempfile::tempdir_in(&self.workspace_path)?;
        if filter_active {
            let dest = temp.path().join("context");
            copy_filtered_context(root, &dest, filter.expect("active filter"))?;
            let resolved = resolve_bind_source(&dest, source)?;
            keeps.temps.push(temp);
            Ok(resolved)
        } else {
            let (source_path, is_file) = resolve_bind_source(root, source)?;
            let dest = temp.path().join("source");
            copy_mount_entry(&source_path, &dest, 0)?;
            keeps.temps.push(temp);
            Ok((dest, is_file))
        }
    }

    fn build_run_mounts(
        &self,
        mounts: &[RunMount],
        stages: &mut [Option<StageState>],
        secrets: &BTreeMap<String, Vec<u8>>,
        env: &mut Vec<String>,
    ) -> Result<(Vec<MountSpec>, RunKeeps)> {
        let workspace = &self.workspace_path;
        let mut specs = Vec::new();
        let mut keeps = RunKeeps::default();
        let mut cache_locks = BTreeMap::new();
        for mount in mounts {
            match &mount.kind {
                RunMountKind::Cache {
                    id,
                    sharing,
                    read_only,
                    mode,
                    uid,
                    gid,
                } => {
                    let apply_owner = |path: &Path| -> Result<()> {
                        fs::set_permissions(path, fs::Permissions::from_mode(*mode))?;
                        if uid.is_some() || gid.is_some() {
                            std::os::unix::fs::chown(path, *uid, *gid)
                                .map_err(|e| BuildError::new(format!("chown cache mount: {e}")))?;
                        }
                        Ok(())
                    };
                    let dir = if *sharing == Sharing::Private {
                        let temp = tempfile::tempdir_in(workspace)?;
                        let path = temp.path().to_path_buf();
                        keeps.temps.push(temp);
                        apply_owner(&path)?;
                        path
                    } else {
                        let key = crate::store::sha256_hex(
                            format!(
                                "cache-v0\n{id}\n{mode}\n{}\n{}",
                                uid.map_or_else(|| "default".to_string(), |v| v.to_string()),
                                gid.map_or_else(|| "default".to_string(), |v| v.to_string())
                            )
                            .as_bytes(),
                        );
                        let path = self.store.cache_mount_path(&key);
                        self.store.pin(&path)?;
                        if !path.is_dir() {
                            fs::create_dir_all(&path)?;
                            let _ = apply_owner(&path);
                        }
                        let kind = match mount.target.as_str() {
                            "/roka/cache"
                            | "/usr/local/cargo/registry"
                            | "/usr/local/cargo/git" => CacheKind::Downloads,
                            _ => CacheKind::Compilation,
                        };
                        self.store.touch_cache_usage(&key, kind);
                        *cache_locks.entry(key).or_insert(false) |= *sharing == Sharing::Locked;
                        path
                    };
                    specs.push(MountSpec::bind(dir, mount.target.clone(), *read_only));
                }
                RunMountKind::BindStage {
                    stage: source_stage,
                    source,
                    read_only,
                } => {
                    let root = self.stage_root(stages, *source_stage)?;
                    let (host, is_file) =
                        self.prepare_bind_mount(&root, source, *read_only, None, &mut keeps)?;
                    specs.push(if is_file {
                        MountSpec::bind_file(host, mount.target.clone(), *read_only)
                    } else {
                        MountSpec::bind(host, mount.target.clone(), *read_only)
                    });
                }
                RunMountKind::BindContext { source, read_only } => {
                    let (host, is_file) = self.prepare_bind_mount(
                        &self.context,
                        source,
                        *read_only,
                        Some(&self.ignore),
                        &mut keeps,
                    )?;
                    specs.push(if is_file {
                        MountSpec::bind_file(host, mount.target.clone(), *read_only)
                    } else {
                        MountSpec::bind(host, mount.target.clone(), *read_only)
                    });
                }
                RunMountKind::BindNamedContext {
                    name,
                    source,
                    read_only,
                } => {
                    let root = self.named_contexts.get(name).ok_or_else(|| {
                        BuildError::new(format!("named context '{name}' is not available"))
                    })?;
                    let filter = if self.opts.named_context_bases.contains_key(name) {
                        None
                    } else if root.join(".dockerignore").is_file() {
                        Some(load_context_ignore(root)?)
                    } else {
                        None
                    };
                    let (host, is_file) = self.prepare_bind_mount(
                        root,
                        source,
                        *read_only,
                        filter.as_ref(),
                        &mut keeps,
                    )?;
                    specs.push(if is_file {
                        MountSpec::bind_file(host, mount.target.clone(), *read_only)
                    } else {
                        MountSpec::bind(host, mount.target.clone(), *read_only)
                    });
                }
                RunMountKind::SecretEnv { id, .. } => {
                    let Some(bytes) = secrets.get(id) else {
                        continue;
                    };
                    let value = std::str::from_utf8(bytes)
                        .ok()
                        .filter(|v| !v.contains('\0'))
                        .ok_or_else(|| BuildError::new(format!(
                            "secret '{id}' must be UTF-8 without NUL to use as an environment variable"
                        )))?;
                    let name = &mount.target;
                    env.retain(|entry| entry.split_once('=').is_none_or(|(k, _)| k != name));
                    env.push(format!("{name}={value}"));
                }
                RunMountKind::Secret {
                    id, mode, uid, gid, ..
                } => {
                    let Some(bytes) = secrets.get(id) else {
                        continue;
                    };
                    if u64::from(*uid) >= self.ids.uids || u64::from(*gid) >= self.ids.gids {
                        return Err(BuildError::new(
                            "secret mount owner is outside the mapped UID/GID range",
                        ));
                    }
                    let temp = tempfile::Builder::new()
                        .permissions(fs::Permissions::from_mode(0o700))
                        .tempdir_in(workspace)?;
                    let secret_path = temp.path().join("secret");
                    fs::write(&secret_path, bytes)?;
                    fs::set_permissions(&secret_path, fs::Permissions::from_mode(*mode & 0o777))?;
                    if *uid != 0 || *gid != 0 {
                        std::os::unix::fs::chown(&secret_path, Some(*uid), Some(*gid))
                            .map_err(|e| BuildError::new(format!("chown secret mount: {e}")))?;
                    }
                    keeps.temps.push(temp);
                    specs.push(MountSpec::bind_file(
                        secret_path,
                        mount.target.clone(),
                        true,
                    ));
                }
                RunMountKind::Tmpfs { size } => {
                    specs.push(MountSpec::tmpfs(mount.target.clone(), *size));
                }
            }
        }
        // Two targets can use the same cache. Lock each key once, in a
        // consistent order across builds, without reordering the mounts.
        for (key, exclusive) in cache_locks {
            keeps
                .locks
                .push(self.store.lock_cache_mount(&key, exclusive)?);
        }
        Ok((specs, keeps))
    }
}

#[derive(Default)]
struct RunKeeps {
    locks: Vec<File>,
    temps: Vec<tempfile::TempDir>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sharing {
    Shared,
    Locked,
    Private,
}

#[derive(Debug)]
struct RunMount {
    target: String,
    kind: RunMountKind,
}

#[derive(Debug)]
enum RunMountKind {
    Cache {
        id: String,
        sharing: Sharing,
        read_only: bool,
        mode: u32,
        uid: Option<u32>,
        gid: Option<u32>,
    },
    BindStage {
        stage: usize,
        source: String,
        read_only: bool,
    },
    BindContext {
        source: String,
        read_only: bool,
    },
    BindNamedContext {
        name: String,
        source: String,
        read_only: bool,
    },
    Secret {
        id: String,
        required: bool,
        mode: u32,
        uid: u32,
        gid: u32,
    },
    SecretEnv {
        id: String,
        required: bool,
    },
    Tmpfs {
        size: Option<u64>,
    },
}

impl RunMount {
    fn cache_key(&self, stages: &[Option<StageState>]) -> Result<Value> {
        Ok(match &self.kind {
            RunMountKind::Cache {
                id,
                sharing,
                read_only,
                mode,
                uid,
                gid,
            } => json!([
                "cache",
                self.target,
                read_only,
                id,
                format!("{sharing:?}"),
                mode,
                uid,
                gid
            ]),
            RunMountKind::BindStage {
                stage,
                source,
                read_only,
            } => {
                let ancestry = stages
                    .get(*stage)
                    .and_then(Option::as_ref)
                    .ok_or_else(|| BuildError::new(format!("source stage {stage} was not built")))?
                    .ancestry();
                json!([
                    "bind-stage",
                    self.target,
                    read_only,
                    source,
                    stage,
                    ancestry
                ])
            }
            RunMountKind::BindContext { source, read_only } => {
                json!(["bind-context", self.target, read_only, source])
            }
            RunMountKind::BindNamedContext {
                name,
                source,
                read_only,
            } => json!(["bind-named-context", self.target, read_only, name, source]),
            RunMountKind::Secret {
                id,
                required,
                mode,
                uid,
                gid,
            } => {
                json!(["secret", self.target, id, required, mode, uid, gid])
            }
            RunMountKind::SecretEnv { id, required } => {
                json!(["secret-env", self.target, id, required])
            }
            RunMountKind::Tmpfs { size } => json!(["tmpfs", self.target, size]),
        })
    }
}

// Docker's tmpfs sizes use powers of 1024, including for MB and GB.
fn parse_tmpfs_size(raw: &str) -> Result<u64> {
    let invalid = || BuildError::new(format!("invalid tmpfs size '{raw}'"));
    let end = raw
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(raw.len());
    let power = match raw[end..].to_ascii_lowercase().as_str() {
        "" | "b" => 0,
        "k" | "kb" | "kib" => 1,
        "m" | "mb" | "mib" => 2,
        "g" | "gb" | "gib" => 3,
        "t" | "tb" | "tib" => 4,
        "p" | "pb" | "pib" => 5,
        _ => return Err(invalid()),
    };
    let bytes = raw[..end].parse::<f64>().map_err(|_| invalid())? * 1024_f64.powi(power);
    if bytes >= i64::MAX as f64 {
        return Err(invalid());
    }
    Ok(bytes as u64)
}

struct ParsedRun {
    body: String,
    mounts: Vec<BTreeMap<String, String>>,
    network: Option<bool>,
}

fn parse_mount_options(
    raw: &str,
    vars: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>> {
    let fields = dockerfile::mount_options(raw)?;
    let mut options = BTreeMap::new();
    if let Some(from) = fields.from {
        options.insert("from".to_string(), from);
    }
    for (key, raw_value) in fields.fields {
        let expanded;
        let value = if raw.starts_with('\'') && raw.ends_with('\'') {
            raw_value
        } else {
            expanded = dockerfile::expand_value(raw_value, vars)?;
            &expanded
        };
        let (key, value) = match key {
            "" => return Err(BuildError::new("empty RUN --mount option")),
            "target" | "dst" | "destination" => ("target", value),
            "source" | "src" => ("source", value),
            "readonly" | "ro" => ("readonly", if value == "ro" { "true" } else { value }),
            "readwrite" | "rw" => (
                "readonly",
                if parse_bool(value)? { "false" } else { "true" },
            ),
            "type" | "id" | "sharing" | "mode" | "size" | "uid" | "gid" | "required" | "env" => {
                (key, value)
            }
            _ => {
                return Err(BuildError::new(format!(
                    "unknown RUN --mount option '{key}'"
                )));
            }
        };
        options.insert(key.to_string(), value.to_string());
    }
    Ok(options)
}

fn parse_run_prefix(args: &str, vars: &BTreeMap<String, String>) -> Result<ParsedRun> {
    let mut rest = args.trim_start();
    let mut mounts = Vec::new();
    let mut network = None;
    while let Some((name, value)) = dockerfile::next_run_flag(&mut rest)? {
        match name {
            "--mount" => mounts.push(parse_mount_options(value, vars)?),
            "--network" => {
                network = Some(match value {
                    "none" => true,
                    "default" | "host" => false,
                    other => {
                        return Err(BuildError::new(format!(
                            "unknown RUN --network value '{other}'"
                        )));
                    }
                });
            }
            "--security" => {
                if value == "insecure" {
                    return Err(BuildError::unsupported(
                        "unsupported RUN --security mode 'insecure'",
                    ));
                }
                if value != "sandbox" {
                    return Err(BuildError::new(format!(
                        "unknown RUN --security mode '{value}'"
                    )));
                }
            }
            "--device" => {
                return Err(BuildError::unsupported("RUN --device requires BuildKit"));
            }
            other => {
                return Err(BuildError::new(format!("unknown RUN flag '{other}'")));
            }
        }
    }
    Ok(ParsedRun {
        body: rest.to_string(),
        mounts,
        network,
    })
}

#[derive(Default)]
struct CopyFlags {
    link: bool,
    parents: bool,
    unpack: Option<bool>,
    checksum: Option<String>,
    from: Option<String>,
    chown: Option<String>,
    chmod: Option<Chmod>,
    exclude: Vec<String>,
}

fn parse_copy_flags<'a>(
    args: &'a str,
    vars: &BTreeMap<String, String>,
    allow_from: bool,
) -> Result<(CopyFlags, &'a str)> {
    let prefix = dockerfile::copy_prefix(args, allow_from)?;
    let mut flags = CopyFlags {
        from: prefix.from,
        ..Default::default()
    };
    let command = if allow_from { "COPY" } else { "ADD" };
    for body in prefix.flags {
        let (name, raw) = body.split_once('=').unwrap_or((body, "true"));
        let value = dockerfile::expand_value(raw, vars)?;
        let requires_value = || {
            if body == name || value.is_empty() {
                Err(BuildError::new(format!(
                    "{command} --{name} requires a value"
                )))
            } else {
                Ok(())
            }
        };
        let boolean = || {
            value
                .parse::<bool>()
                .map_err(|_| BuildError::new(format!("{command} --{name} expects true or false")))
        };
        match name {
            "link" => flags.link = boolean()?,
            "parents" if allow_from => flags.parents = boolean()?,
            "unpack" if !allow_from => flags.unpack = Some(boolean()?),
            "checksum" if !allow_from => {
                requires_value()?;
                if flags.checksum.replace(value).is_some() {
                    return Err(BuildError::new("duplicate ADD --checksum"));
                }
            }
            "chown" => {
                requires_value()?;
                flags.chown = Some(value);
            }
            "chmod" => {
                requires_value()?;
                flags.chmod = Some(Chmod::parse(&value)?);
            }
            "exclude" => {
                requires_value()?;
                flags.exclude.push(value);
            }
            "keep-git-dir" if !allow_from => {
                return Err(BuildError::unsupported(
                    "ADD --keep-git-dir requires a Git source",
                ));
            }
            other => {
                return Err(BuildError::new(format!("unknown {command} flag --{other}")));
            }
        }
    }
    Ok((flags, prefix.body))
}

fn parse_key_values(
    args: &str,
    vars: &BTreeMap<String, String>,
    allow_legacy: bool,
) -> Result<Vec<(String, String)>> {
    let trimmed = args.trim();
    if trimmed.is_empty() {
        return Err(BuildError::new("missing key/value arguments"));
    }
    // Detect the legacy `KEY value with spaces` form before lexing.
    let first_end = dockerfile::find_unquoted_space(trimmed).unwrap_or(trimmed.len());
    let first_token = &trimmed[..first_end];
    if allow_legacy && !first_token.contains('=') {
        let key = dockerfile::expand_words(first_token, vars)?;
        if key.len() != 1 || key[0].is_empty() {
            return Err(BuildError::new(format!("invalid key '{first_token}'")));
        }
        validate_key(&key[0])?;
        let rest = trimmed[first_end..].trim();
        if rest.is_empty() {
            return Err(BuildError::new(format!("missing value for '{}'", key[0])));
        }
        let value = dockerfile::expand_value(rest, vars)?;
        return Ok(vec![(key[0].clone(), value)]);
    }
    let words = dockerfile::expand_words(trimmed, vars)?;
    if words.is_empty() {
        return Err(BuildError::new("missing key/value arguments"));
    }
    let mut out = Vec::new();
    for word in words {
        let (key, value) = word
            .split_once('=')
            .ok_or_else(|| BuildError::new(format!("expected KEY=VALUE, got '{word}'")))?;
        validate_key(key)?;
        out.push((key.to_string(), value.to_string()));
    }
    Ok(out)
}

fn validate_key(key: &str) -> Result<()> {
    if key.is_empty()
        || key
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b == b'=' || b == 0)
    {
        return Err(BuildError::new(format!("invalid key '{key}'")));
    }
    Ok(())
}

fn parse_bool(value: &str) -> Result<bool> {
    match value {
        "true" | "1" | "yes" => Ok(true),
        "false" | "0" | "no" => Ok(false),
        other => Err(BuildError::new(format!("invalid boolean value '{other}'"))),
    }
}

fn strip_leading_slash(value: &str) -> String {
    value.trim_start_matches('/').to_string()
}

fn resolve_bind_source(root: &Path, relative: &str) -> Result<(PathBuf, bool)> {
    let mut parts: Vec<&str> = Vec::new();
    for part in relative.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                return Err(BuildError::new(format!(
                    "mount source '{relative}' escapes its root"
                )));
            }
            other => {
                if other.contains('\0') {
                    return Err(BuildError::new("mount source contains NUL"));
                }
                parts.push(other);
            }
        }
    }
    if parts.is_empty() {
        return Ok((root.to_path_buf(), false));
    }
    let mut current = root.to_path_buf();
    for (index, part) in parts.iter().enumerate() {
        current.push(part);
        let meta = fs::symlink_metadata(&current)
            .map_err(|e| BuildError::new(format!("resolve mount source /{relative}: {e}")))?;
        if meta.file_type().is_symlink() {
            return Err(BuildError::new(format!(
                "mount source '{relative}' traverses a symlink"
            )));
        }
        if index + 1 < parts.len() {
            if !meta.is_dir() {
                return Err(BuildError::new(format!(
                    "mount source '{relative}' traverses a non-directory"
                )));
            }
            continue;
        }
        if meta.is_dir() {
            return Ok((current, false));
        }
        if meta.is_file() {
            return Ok((current, true));
        }
        return Err(BuildError::new(format!(
            "mount source '{relative}' is not a regular file or directory"
        )));
    }
    unreachable!()
}

fn copy_mount_entry(source: &Path, dest: &Path, depth: u32) -> Result<()> {
    if depth > 256 {
        return Err(BuildError::new("bind mount source tree is too deep"));
    }
    let meta = fs::symlink_metadata(source)
        .map_err(|e| BuildError::new(format!("inspect mount source {}: {e}", source.display())))?;
    if meta.file_type().is_symlink() {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        let target = fs::read_link(source)?;
        std::os::unix::fs::symlink(target, dest)?;
        return Ok(());
    }
    if meta.is_dir() {
        fs::create_dir_all(dest)?;
        let mut names = Vec::new();
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            if let Some(name) = entry.file_name().to_str().map(str::to_string) {
                names.push(name);
            }
        }
        names.sort();
        for name in names {
            copy_mount_entry(&source.join(&name), &dest.join(&name), depth + 1)?;
        }
        fs::set_permissions(dest, meta.permissions())?;
        return Ok(());
    }
    if meta.is_file() {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(source, dest)?;
        fs::set_permissions(dest, meta.permissions())?;
        return Ok(());
    }
    Err(BuildError::new(format!(
        "bind mount source {} is a special file",
        source.display()
    )))
}

fn copy_filtered_context(root: &Path, dest: &Path, rules: &IgnoreRules) -> Result<()> {
    copy_filtered_context_entry(root, "", dest, rules, 0)?;
    Ok(())
}

fn copy_filtered_context_entry(
    root: &Path,
    relative: &str,
    dest: &Path,
    rules: &IgnoreRules,
    depth: u32,
) -> Result<bool> {
    if depth > 256 {
        return Err(BuildError::new("build context tree is too deep"));
    }
    let source = if relative.is_empty() {
        root.to_path_buf()
    } else {
        root.join(relative)
    };
    let meta = fs::symlink_metadata(&source)
        .map_err(|e| BuildError::new(format!("inspect build context /{relative}: {e}")))?;
    if !relative.is_empty() && rules.excluded(Path::new(relative)) {
        if meta.is_dir() && !meta.file_type().is_symlink() && rules.has_includes() {
            let mut names = Vec::new();
            for entry in fs::read_dir(&source)? {
                let entry = entry?;
                if let Some(name) = entry.file_name().to_str().map(str::to_string) {
                    names.push(name);
                }
            }
            names.sort();
            let mut any = false;
            for name in names {
                let child = format!("{relative}/{name}");
                if copy_filtered_context_entry(root, &child, &dest.join(&name), rules, depth + 1)? {
                    any = true;
                }
            }
            if any {
                fs::create_dir_all(dest)?;
                fs::set_permissions(dest, meta.permissions())?;
            }
            return Ok(any);
        }
        return Ok(false);
    }
    if meta.file_type().is_symlink() {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        let target = fs::read_link(&source)?;
        std::os::unix::fs::symlink(target, dest)?;
        return Ok(true);
    }
    if meta.is_dir() {
        fs::create_dir_all(dest)?;
        let mut names = Vec::new();
        for entry in fs::read_dir(&source)? {
            let entry = entry?;
            if let Some(name) = entry.file_name().to_str().map(str::to_string) {
                names.push(name);
            }
        }
        names.sort();
        for name in names {
            let child = if relative.is_empty() {
                name.clone()
            } else {
                format!("{relative}/{name}")
            };
            copy_filtered_context_entry(root, &child, &dest.join(&name), rules, depth + 1)?;
        }
        fs::set_permissions(dest, meta.permissions())?;
        return Ok(true);
    }
    if meta.is_file() {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(&source, dest)?;
        fs::set_permissions(dest, meta.permissions())?;
        return Ok(true);
    }
    Ok(false)
}

fn read_image_text(root: &Path, relative: &str) -> Option<String> {
    let mut current = root.to_path_buf();
    for (index, part) in relative.split('/').enumerate() {
        if part.is_empty() || part == "." || part == ".." {
            return None;
        }
        current.push(part);
        let meta = fs::symlink_metadata(&current).ok()?;
        if meta.file_type().is_symlink() {
            return None;
        }
        if index + 1 == relative.split('/').count() {
            if !meta.is_file() {
                return None;
            }
        } else if !meta.is_dir() {
            return None;
        }
    }
    fs::read_to_string(&current).ok()
}

fn lookup_group(root: &Path, group: &str) -> Result<Option<u64>> {
    let Some(text) = read_image_text(root, "etc/group") else {
        return Ok(None);
    };
    for line in text.lines() {
        let cols: Vec<&str> = line.split(':').collect();
        if cols.len() >= 3 && cols[0] == group {
            let gid: u64 = cols[2]
                .parse()
                .map_err(|_| BuildError::new("invalid gid in /etc/group"))?;
            return Ok(Some(gid));
        }
    }
    Ok(None)
}

fn command_preview(argv: &[String]) -> String {
    let joined = argv.join(" ");
    let mut preview: String = joined.chars().take(120).collect();
    if joined.chars().count() > 120 {
        preview.push_str("...");
    }
    preview
}

#[cfg(target_os = "linux")]
fn mount_overlay(
    lower: &Path,
    delta: Option<&Path>,
    upper: &Path,
    work: &Path,
    merged: &Path,
) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let mut base = Vec::new();
    base.extend_from_slice(b"lowerdir=");
    if let Some(delta) = delta {
        base.extend_from_slice(delta.as_os_str().as_bytes());
        base.push(b':');
    }
    base.extend_from_slice(lower.as_os_str().as_bytes());
    base.extend_from_slice(b",upperdir=");
    base.extend_from_slice(upper.as_os_str().as_bytes());
    base.extend_from_slice(b",workdir=");
    base.extend_from_slice(work.as_os_str().as_bytes());
    let target = CString::new(merged.as_os_str().as_bytes()).ok();
    let Some(target) = target else {
        return false;
    };
    let modes: &[&[u8]] = if delta.is_some() {
        &[b",userxattr,index=off,metacopy=off,redirect_dir=nofollow"]
    } else {
        &[b",userxattr", b""]
    };
    for suffix in modes {
        let mut opts = base.clone();
        opts.extend_from_slice(suffix);
        let Ok(opts_c) = CString::new(opts) else {
            continue;
        };
        let result = unsafe {
            libc::mount(
                c"overlay".as_ptr(),
                target.as_ptr(),
                c"overlay".as_ptr(),
                0,
                opts_c.as_ptr().cast(),
            )
        };
        if result == 0 {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_build_and_push_futures_can_run_on_tokio_workers() {
        fn require_send<T: Send>(_: T) {}

        let opts = BuildOptions::new(".");
        let destination = ImageRef::parse("localhost/app:dev").unwrap();
        require_send(build(opts.clone()));
        require_send(crate::push_images(&[], &destination));
        require_send(build_and_push(opts.clone(), &destination));
        require_send(build_and_push_platforms(
            opts,
            &[Platform::host()],
            &destination,
        ));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn dependency_links_stay_private_and_survive_cache_collection() -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        let tmp = tempfile::tempdir()?;
        let store = Store::new(tmp.path().join("store"))?;
        let active = store.clone().begin_build()?;
        let upper = tmp.path().join("upper");
        fs::create_dir_all(upper.join("dir"))?;
        fs::write(upper.join("a"), b"initial")?;
        fs::hard_link(upper.join("a"), upper.join("dir/b"))?;
        fs::hard_link(upper.join("a"), tmp.path().join("outside"))?;
        assert!(active.inspect_delta(&upper).is_none());
        fs::remove_file(tmp.path().join("outside"))?;
        let (bytes, groups) = active.inspect_delta(&upper).unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].len(), 2);
        let lower = active.lower_path("deps");
        active.pin(&lower)?;
        active.publish_delta("deps", &upper, bytes)?;
        store.maintenance(0)?;
        assert_eq!(active.inspect_delta(&lower).unwrap().0, bytes);

        let private = tmp.path().join("private");
        fs::create_dir_all(private.join("dir"))?;
        for name in ["a", "dir/b"] {
            fs::copy(lower.join(name), private.join(name))?;
        }
        let times = |name: &str| private.join(name).metadata().unwrap().modified().unwrap();
        let before = (times(""), times("dir"));
        restore_links(&private, &groups)?;
        assert_eq!(before, (times(""), times("dir")));
        assert_eq!(private.join("a").metadata()?.nlink(), 2);
        fs::write(private.join("dir/b"), b"edited")?;
        assert_eq!(fs::read(private.join("a"))?, b"edited");
        assert_eq!(fs::read(lower.join("a"))?, b"initial");
        drop(active);
        store.maintenance(0)?;
        assert!(!lower.exists());
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn large_copy_readers_do_not_share_offsets() -> Result<()> {
        use std::io::{Read, Seek, Write};
        let mut file = tempfile::tempfile()?;
        file.write_all(b"abcdefgh")?;
        file.rewind()?;
        let mut merge = TarReader {
            file: &file,
            offset: 0,
        };
        let mut compressed = &file;
        let mut buf = [0; 3];
        compressed.read_exact(&mut buf)?;
        assert_eq!(buf, *b"abc");
        merge.read_exact(&mut buf)?;
        assert_eq!(buf, *b"abc");
        merge.read_exact(&mut buf)?;
        assert_eq!(buf, *b"def");
        compressed.read_exact(&mut buf)?;
        assert_eq!(buf, *b"def");
        let mut rest = Vec::new();
        merge.read_to_end(&mut rest)?;
        assert_eq!(rest, b"gh");
        Ok(())
    }

    #[test]
    fn scratch_copy_stays_compressed_until_an_instruction_needs_the_tree() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let context = dir.path().join("context");
        fs::create_dir_all(context.join("src"))?;
        let input = context.join("src/file");
        let opts = BuildOptions::new(&context);
        let plan = Plan::parse(
            dockerfile::parse("FROM scratch\nCOPY src /app\nCMD [\"/app/file\"]\n")?,
            &opts,
        )?;
        let store = Store::new(dir.path().join("store"))?.begin_build()?;
        for byte in [1, 1, 2] {
            // A first build, a hit and a same-size nested edit.
            fs::write(&input, vec![byte; 256 * 1024])?;
            let workspace = store.workdir()?;
            let engine = Engine {
                cancelled: AtomicBool::new(false),
                opts: &opts,
                store: store.clone(),
                workspace_path: workspace.path().to_path_buf(),
                context: context.clone(),
                ignore: IgnoreRules::default(),
                ids: IdMap2::detect(),
                overlay: false,
                bases: HashMap::new(),
                deferred: None,
                named_contexts: HashMap::new(),
            };
            let mut stage = engine.initial_stage(&plan.stages[0], &[])?;
            for instruction in &plan.stages[0].instructions {
                engine.execute_instruction(&mut stage, instruction, &mut [], &plan)?;
            }
            assert_eq!(stage.layers.len(), 1);
            assert!(stage.tree.is_none());
            assert_eq!(fs::read_dir(workspace.path())?.count(), 0);
            engine.materialize_stage(&mut stage)?;
            let tree = stage.tree.as_ref().unwrap();
            assert_eq!(fs::read(tree.root.join("app/file"))?, fs::read(&input)?);
        }
        Ok(())
    }

    #[test]
    fn directory_preview_uses_live_bytes_and_rejects_bad_size_hints() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let context = dir.path().join("context");
        fs::create_dir_all(context.join("src"))?;
        let input = context.join("src/file");
        fs::write(&input, vec![1; 256 * 1024])?;
        fs::hard_link(&input, context.join("src/linked"))?;
        std::os::unix::fs::symlink("file", context.join("src/symlink"))?;
        let opts = BuildOptions::new(&context);
        let plan = Plan::parse(dockerfile::parse("FROM scratch\nCOPY src /out\n")?, &opts)?;
        let store = Store::new(dir.path().join("store"))?.begin_build()?;
        let workspace = store.workdir()?;
        let engine = Engine {
            cancelled: AtomicBool::new(false),
            opts: &opts,
            store,
            workspace_path: workspace.path().to_path_buf(),
            context,
            ignore: IgnoreRules::default(),
            ids: IdMap2::detect(),
            overlay: false,
            bases: HashMap::new(),
            deferred: None,
            named_contexts: HashMap::new(),
        };
        let instruction = &plan.stages[0].instructions[0];
        let stage = engine.initial_stage(&plan.stages[0], &[])?;
        let mut ordinary = engine.initial_stage(&plan.stages[0], &[])?;
        engine.execute_instruction(&mut ordinary, instruction, &mut [], &plan)?;
        let layer = &ordinary.layers[0];
        assert!(engine.read_next_copy(&stage, layer, instruction).is_none());
        let key = engine.ancestry_key(vec![&layer.diff_id], json!(["copy-dest-v0", "/out", false]));
        let set_hint = |n| {
            engine.store.write_copy_destination(
                &key,
                vec![CopyHint {
                    digest: layer.digest.clone(),
                    checkpoints: vec![0; n],
                }],
            )
        };
        set_hint(1)?;
        assert!(engine.read_next_copy(&stage, layer, instruction).is_none());
        set_hint(3)?;
        let read = || {
            engine
                .read_next_copy(&stage, layer, instruction)
                .unwrap()
                .bytes
        };
        let initial = read();
        assert_eq!(
            format!("sha256:{}", crate::store::sha256_hex(&initial)),
            layer.diff_id
        );
        let stamp = input.metadata()?.modified()?;
        fs::write(&input, vec![2; 256 * 1024])?;
        File::open(&input)?.set_modified(stamp)?;
        let changed = read();
        assert_ne!(changed, initial);
        let mut clean = engine.initial_stage(&plan.stages[0], &[])?;
        engine.execute_instruction(&mut clean, instruction, &mut [], &plan)?;
        assert_eq!(
            format!("sha256:{}", crate::store::sha256_hex(&changed)),
            clean.layers[0].diff_id
        );
        set_hint(64)?;
        assert!(engine.read_next_copy(&stage, layer, instruction).is_none());
        set_hint(3)?;
        for args in [
            "--chown=1 src /out",
            "src/* /out",
            "src src /out",
            "--link src /out",
        ] {
            let instruction = dockerfile::parse(&format!("COPY {args}\n"))?.pop().unwrap();
            assert!(engine.read_next_copy(&stage, layer, &instruction).is_none());
        }
        Ok(())
    }

    #[test]
    fn compressed_siblings_flush_before_a_merge() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let context = dir.path().join("context");
        fs::create_dir_all(context.join("src"))?;
        fs::write(context.join("src/value"), "from-stage")?;
        fs::write(context.join("local"), "from-context")?;
        let opts = BuildOptions::new(&context);
        let plan = Plan::parse(
            dockerfile::parse(
                "FROM scratch\nWORKDIR /out\nCOPY src /out/tree\nCOPY local /out/tree/\n",
            )?,
            &opts,
        )?;
        let store = Store::new(dir.path().join("store"))?.begin_build()?;
        let workspace = store.workdir()?;
        let engine = Engine {
            cancelled: AtomicBool::new(false),
            opts: &opts,
            store,
            workspace_path: workspace.path().to_path_buf(),
            context,
            ignore: IgnoreRules::default(),
            ids: IdMap2::detect(),
            overlay: false,
            bases: HashMap::new(),
            deferred: None,
            named_contexts: HashMap::new(),
        };
        let mut stage = engine.initial_stage(&plan.stages[0], &[])?;
        let instructions = &plan.stages[0].instructions;
        engine.execute_instruction(&mut stage, &instructions[0], &mut [], &plan)?;
        let root = stage.tree.as_ref().unwrap().root.clone();
        std::os::unix::fs::symlink("/out", root.join("alias"))?;
        std::os::unix::fs::symlink("absent", root.join("out/link"))?;
        assert!(stage.fresh_child("/out", "/out/tree"));
        for (cwd, target) in [
            ("/out", "/out/link"),
            ("/alias", "/alias/child"),
            ("/out", "/out/dir/child"),
            ("/out", "/other"),
        ] {
            assert!(!stage.fresh_child(cwd, target));
        }
        let mut source = engine.initial_stage(&plan.stages[0], &[])?;
        engine.execute_instruction(&mut source, &instructions[1], &mut [], &plan)?;
        engine.append_copy(&mut stage, source.layers.pop().unwrap(), Some("/out/tree"))?;
        assert!(!stage.fresh_child("/out", "/out/tree"));
        assert!(stage.fresh_child("/out", "/out/other"));
        assert!(!root.join("out/tree").exists());
        engine.execute_instruction(&mut stage, &instructions[2], &mut [], &plan)?;
        assert!(stage.pending.is_empty());
        assert_eq!(fs::read(root.join("out/tree/value"))?, b"from-stage");
        assert_eq!(fs::read(root.join("out/tree/local"))?, b"from-context");
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn restore_dependency_links_preserves_parent_time_and_rejects_partial_sets() -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir()?;
        let store = Store::new(dir.path().join("store"))?;
        let root = dir.path().join("upper");
        fs::create_dir_all(root.join("sub"))?;
        let first = root.join("first");
        let second = root.join("sub/second");
        fs::write(&first, "v1")?;
        fs::hard_link(&first, &second)?;
        let (_, groups) = store.inspect_delta(&root).unwrap();
        assert_eq!(groups.len(), 1);
        fs::hard_link(&first, dir.path().join("outside"))?;
        assert!(store.inspect_delta(&root).is_none());
        fs::remove_file(dir.path().join("outside"))?;
        fs::remove_file(&second)?;
        fs::write(&second, "v1")?;
        let stamp = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(42);
        for parent in [&root, &root.join("sub")] {
            File::open(parent)?.set_modified(stamp)?;
        }
        restore_links(&root, &groups)?;
        assert_eq!(first.metadata()?.ino(), second.metadata()?.ino());
        assert_eq!(root.metadata()?.modified()?, stamp);
        assert_eq!(root.join("sub").metadata()?.modified()?, stamp);
        fs::write(&first, "v2")?;
        assert_eq!(fs::read(&second)?, b"v2");
        Ok(())
    }

    #[test]
    fn failed_run_keeps_a_bounded_utf8_tail() {
        use std::io::Write;
        let mut file = tempfile::tempfile().unwrap();
        assert_eq!(output_tail(&file).unwrap(), "");
        file.write_all("hello".as_bytes()).unwrap();
        file.write_all("箱".repeat(10000).as_bytes()).unwrap();
        file.write_all(&vec![b'\n'; 20000]).unwrap();
        assert_eq!(output_tail(&file).unwrap(), "箱".repeat(4000));
    }

    #[test]
    fn parses_copy_and_run_flags() {
        let vars = BTreeMap::from([
            ("TARGETARCH".to_string(), "arm64".to_string()),
            ("ROKA_PACKAGE_CACHE".to_string(), "default".to_string()),
        ]);
        let (flags, rest) = parse_copy_flags(
            "--from=build --chown=1000:1000 --chmod=0755 /out/ /app/",
            &vars,
            true,
        )
        .unwrap();
        assert_eq!(flags.from.as_deref(), Some("build"));
        assert_eq!(flags.chown.as_deref(), Some("1000:1000"));
        assert_eq!(flags.chmod, Some(Chmod::Octal(0o755)));
        assert_eq!(rest, "/out/ /app/");

        let run = parse_run_prefix(
            "--mount=type=cache,target=/roka/cache,id=cache-${TARGETARCH},sharing=locked --network=none echo hi && echo done",
            &vars,
        )
        .unwrap();
        assert_eq!(run.body, "echo hi && echo done");
        assert_eq!(run.network, Some(true));
        assert_eq!(run.mounts.len(), 1);
        assert_eq!(run.mounts[0]["id"], "cache-arm64");
        let run = parse_run_prefix(
            "--mount='type=bind,from=build,source=$TARGETARCH,target=/mnt' true",
            &vars,
        )
        .unwrap();
        assert_eq!(run.mounts[0]["from"], "build");
        assert_eq!(run.mounts[0]["source"], "$TARGETARCH");
        let vars = BTreeMap::from([("NAME".into(), "file,from=other".into())]);
        let run = parse_run_prefix("--mount=target=/mnt,source=$NAME true", &vars).unwrap();
        assert_eq!(run.mounts[0]["source"], "file,from=other");
        assert!(!run.mounts[0].contains_key("from"));
        assert!(parse_run_prefix("--unknown=1 true", &vars).is_err());
        assert!(
            parse_copy_flags("--link=true a b", &vars, true)
                .unwrap()
                .0
                .link
        );
        assert!(
            !parse_copy_flags("--link=false a b", &vars, true)
                .unwrap()
                .0
                .link
        );
        assert!(parse_copy_flags("--link=typo a b", &vars, true).is_err());
        assert!(parse_copy_flags("--link a b", &vars, false).unwrap().0.link);
    }

    #[test]
    fn run_secrets_are_ephemeral_and_env_only_mounts_have_no_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut opts = BuildOptions::new(dir.path());
        let input = dir.path().join("input");
        fs::write(&input, "private value")?;
        opts.secrets.insert("token".into(), input);
        let plan = Plan::parse(
            dockerfile::parse("FROM scratch\nENV KEY=original\n")?,
            &opts,
        )?;
        let store = Store::new(dir.path().join("store"))?.begin_build()?;
        let workspace = store.workdir()?;
        let engine = Engine {
            cancelled: AtomicBool::new(false),
            opts: &opts,
            store,
            workspace_path: workspace.path().to_path_buf(),
            context: dir.path().to_owned(),
            ignore: IgnoreRules::default(),
            ids: IdMap2::detect(),
            overlay: false,
            bases: HashMap::new(),
            deferred: None,
            named_contexts: HashMap::new(),
        };
        let mut stage = engine.initial_stage(&plan.stages[0], &[])?;
        engine.execute_instruction(&mut stage, &plan.stages[0].instructions[0], &mut [], &plan)?;
        let parse = |args: &str| {
            let parsed = parse_run_prefix(args, &BTreeMap::new())?;
            engine.parse_run_mounts(&parsed.mounts, &stage, &plan)
        };
        let mounts = parse(
            "--mount=type=secret,id=token,env=KEY,required \
             --mount=type=secret,target=/private/token,env=OTHER,mode=0440,uid=0,gid=0 \
             --mount=type=secret,source=token \
             --mount=type=secret,id=absent,env=UNSET \
             --mount=type=tmpfs,dst=/work,size=1.5MiB true",
        )?;
        assert!(engine.read_secret("absent", false)?.is_none());
        assert!(engine.read_secret("absent", true).is_err());
        let secrets =
            BTreeMap::from([("token".into(), engine.read_secret("token", true)?.unwrap())]);
        let mut env = engine.env_for_run(&stage, None, true);
        let (specs, keep) = engine.build_run_mounts(&mounts, &mut [], &secrets, &mut env)?;
        assert!(env.contains(&"KEY=private value".into()));
        assert!(env.contains(&"OTHER=private value".into()));
        assert!(!env.contains(&"KEY=original".into()));
        assert!(!env.iter().any(|v| v.starts_with("UNSET=")));
        assert_eq!(engine.vars(&stage)["KEY"], "original");
        assert_eq!(specs.len(), 3);
        assert_eq!(specs[0].target, "/private/token");
        assert_eq!(specs[1].target, "/run/secrets/token");
        assert!(specs[0].read_only && specs[1].read_only);
        assert_eq!(specs[2].tmpfs_size, Some(1572864));
        let file = specs[0].source.as_ref().unwrap();
        assert_eq!(file.metadata()?.permissions().mode() & 0o777, 0o440);
        assert_eq!(fs::read(file)?, b"private value");
        drop(keep);
        assert!(!file.exists());
        for invalid in [
            "type=secret,id=..",
            "type=secret,id=a,source=b",
            "type=secret,id=a,env=BAD=NAME",
            "type=secret,id=a,uid=4294967295",
            "type=secret,id=a,gid=-1",
            "type=tmpfs,target=/work,size=1bogus",
            "type=tmpfs,target=/work,size=-5",
            "type=tmpfs,target=/work,size=99999999999999999999T",
        ] {
            assert!(
                parse(&format!("--mount={invalid} true")).is_err(),
                "{invalid}"
            );
        }
        Ok(())
    }

    #[test]
    fn repeated_cache_mounts_take_one_lock_with_the_strongest_mode() -> Result<()> {
        use Sharing::{Locked, Shared};
        use std::fs::TryLockError;

        let dir = tempfile::tempdir()?;
        let store = Store::new(dir.path().join("store"))?.begin_build()?;
        for (first, second) in [
            (Shared, Shared),
            (Shared, Locked),
            (Locked, Shared),
            (Locked, Locked),
        ] {
            let active = store.clone();
            let (send, receive) = std::sync::mpsc::channel();
            // A regression would block on the process's own lock. Bound the
            // wait independently of the RUN timeout, which starts later.
            std::thread::spawn(move || {
                let opts = BuildOptions::new(".");
                let engine = Engine {
                    cancelled: AtomicBool::new(false),
                    opts: &opts,
                    workspace_path: active.root().to_owned(),
                    store: active,
                    context: opts.context.clone(),
                    ignore: IgnoreRules::default(),
                    ids: IdMap2::detect(),
                    overlay: false,
                    bases: HashMap::new(),
                    deferred: None,
                    named_contexts: HashMap::new(),
                };
                let mount = |target: &str, sharing| RunMount {
                    target: target.into(),
                    kind: RunMountKind::Cache {
                        id: "deps".into(),
                        sharing,
                        read_only: false,
                        mode: 0o755,
                        uid: None,
                        gid: None,
                    },
                };
                let mounts = [mount("/z", first), mount("/a", second)];
                let result =
                    engine.build_run_mounts(&mounts, &mut [], &BTreeMap::new(), &mut Vec::new());
                let _ = send.send(result);
            });
            let (specs, keeps) = receive
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap()?;
            assert_eq!(keeps.locks.len(), 1);
            assert_eq!(
                [specs[0].target.as_str(), specs[1].target.as_str()],
                ["/z", "/a"]
            );
            assert_eq!(specs[0].source, specs[1].source);
            let key = specs[0]
                .source
                .as_ref()
                .unwrap()
                .file_name()
                .unwrap()
                .to_str()
                .unwrap();
            let other = File::open(store.lock_path(key))?;
            assert!(matches!(other.try_lock(), Err(TryLockError::WouldBlock)));
            assert_eq!(
                other.try_lock_shared().is_ok(),
                first == Shared && second == Shared
            );
            drop(keeps);
            other.try_lock().unwrap();
        }
        Ok(())
    }

    #[test]
    fn run_mount_aliases_match_docker_and_typos_are_terminal() {
        let parse_mount_options = |raw: &str| super::parse_mount_options(raw, &BTreeMap::new());
        let cache = parse_mount_options("type=cache,target=/cache").unwrap();
        for alias in ["dst", "destination"] {
            assert_eq!(
                parse_mount_options(&format!("type=cache,{alias}=/cache")).unwrap(),
                cache
            );
        }
        let bind = parse_mount_options("type=bind,source=src,target=/work,readonly=false").unwrap();
        for alias in ["rw", "readwrite", "readwrite=true"] {
            assert_eq!(
                parse_mount_options(&format!("type=bind,src=src,dst=/work,{alias}")).unwrap(),
                bind
            );
        }
        assert_eq!(
            parse_mount_options("type=bind,target=/work,readwrite=false").unwrap()["readonly"],
            "true"
        );
        for invalid in [
            "type=cache,destnation=/cache",
            "type=bind,dst=/work,readwrite=maybe",
        ] {
            assert!(!parse_mount_options(invalid).unwrap_err().is_unsupported());
        }
    }

    #[test]
    fn parses_env_legacy_and_modern_forms() {
        let vars = BTreeMap::from([("BASE".into(), "value".into())]);
        let legacy = parse_key_values("MESSAGE hello world", &vars, true).unwrap();
        assert_eq!(legacy, vec![("MESSAGE".into(), "hello world".into())]);
        let modern = parse_key_values("A=1 B=\"two words\" C=$BASE", &vars, true).unwrap();
        assert_eq!(
            modern,
            vec![
                ("A".into(), "1".into()),
                ("B".into(), "two words".into()),
                ("C".into(), "value".into())
            ]
        );
        assert!(parse_key_values("BROKEN", &vars, false).is_err());
    }

    #[test]
    fn octal_mode_and_bool_validation() {
        assert_eq!(parse_octal_mode("0755").unwrap(), 0o755);
        assert_eq!(parse_octal_mode("644").unwrap(), 0o644);
        assert!(parse_octal_mode("0888").is_err());
        assert!(parse_octal_mode("17555").is_err());
        assert!(parse_bool("true").unwrap());
        assert!(parse_bool("maybe").is_err());
    }
}
