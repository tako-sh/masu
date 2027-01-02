#[cfg(target_os = "macos")]
use crate::machine;
use clap::{Args, Parser, Subcommand};
use roka_oci::network::PortProtocol;
use std::path::PathBuf;

#[derive(Parser)]
#[command(version, about = "Build and run rootless Linux containers")]
pub(crate) struct Cli {
    #[command(subcommand)]
    pub(crate) command: Command,
}

#[derive(Subcommand, serde::Serialize, serde::Deserialize)]
pub(crate) enum Command {
    /// Check Linux prerequisites and the running supervisor without starting a container
    #[cfg(target_os = "linux")]
    Doctor,
    /// Manage the local runtime
    #[command(subcommand)]
    System(SystemCommand),
    /// Control the shared Linux VM
    #[cfg(target_os = "macos")]
    Machine {
        #[command(subcommand)]
        action: machine::Action,
    },
    /// Run a multi-service Compose project
    Compose(Box<crate::compose::Compose>),
    /// Build an image from a Dockerfile
    Build(BuildArgs),
    /// Download an image into the local runtime
    Pull {
        image: String,
        /// Select a Linux image platform (macOS also supports linux/amd64)
        #[arg(long)]
        platform: Option<String>,
    },
    /// List local images and tags
    Images {
        #[arg(long)]
        json: bool,
    },
    /// Give a local image another name
    Tag { source: String, target: String },
    /// Publish a local image to a registry without rebuilding
    Push {
        image: String,
        destination: Option<String>,
    },
    /// Write a single-image OCI archive to stdout or a new file
    Save {
        image: String,
        #[arg(short, long)]
        #[serde(skip)]
        output: Option<PathBuf>,
    },
    /// Install or remove trusted local .test HTTPS domains
    #[serde(skip)]
    Portless(crate::domain::Portless),
    /// Import from a local Docker Desktop or OrbStack context using the Docker CLI
    #[serde(skip)]
    Import(crate::import::Import),
    /// Load a single-image OCI or Docker archive and optionally tag it
    Load {
        #[arg(short, long)]
        input: PathBuf,
        #[arg(short, long)]
        tag: Option<String>,
    },
    /// Manage local runtime images
    #[command(subcommand)]
    Image(ImageCommand),
    /// Manage named volumes created by run
    #[command(subcommand)]
    Volume(VolumeCommand),
    /// Create and start a container
    Run(RunArgs),
    /// List running containers
    Ps {
        /// Include stopped containers
        #[arg(short, long)]
        all: bool,
        /// Emit the complete list as JSON
        #[arg(long)]
        #[serde(default)]
        json: bool,
    },
    /// Show the state of a container
    Inspect { container: String },
    /// Print command health and lifecycle state as JSON
    Health { container: String },
    /// Stream a task snapshot and subsequent lifecycle events as JSON lines
    Events { container: String },
    /// Print cumulative resource counters for named tasks or all running tasks
    Stats { containers: Vec<String> },
    /// Print the container's retained output
    Logs {
        container: String,
        /// Continue reading until the container exits
        #[arg(short, long)]
        #[serde(default)]
        follow: bool,
        /// Start with the last N lines of each stream
        #[arg(long, value_name = "N")]
        #[serde(default)]
        tail: Option<usize>,
        /// Include lines received since a duration ago (10m) or RFC3339 instant
        #[arg(long,value_parser=roka_oci::client::parse_since)]
        #[serde(default)]
        since: Option<std::time::SystemTime>,
        /// Prefix each line with its UTC ingestion time
        #[arg(long)]
        #[serde(default)]
        timestamps: bool,
    },
    /// Run a command in a live container. Use -it for an interactive shell
    Exec {
        /// Stream binary stdin and output without the diagnostic limits
        #[arg(short, long)]
        #[serde(default)]
        interactive: bool,
        /// Allocate a controlling terminal
        #[arg(short, long)]
        #[serde(default)]
        tty: bool,
        /// Stream binary output without forwarding stdin
        #[arg(long)]
        #[serde(default)]
        stream: bool,
        #[arg(skip)]
        #[serde(default)]
        size: Option<(u16, u16)>,
        container: String,
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Start a stopped container
    Start { container: String },
    /// Stop a container gracefully
    Stop {
        container: String,
        /// Seconds before forcing termination
        #[arg(short, long, default_value_t = 10)]
        time: u64,
    },
    /// Remove a stopped container
    Rm { container: String },
}

#[derive(Subcommand, serde::Serialize, serde::Deserialize)]
pub(crate) enum SystemCommand {
    /// Install or upgrade the adjacent binaries and embedded systemd user units
    #[cfg(target_os = "linux")]
    Install,
    /// Show local image and build cache usage and count containers and volumes
    Df {
        #[arg(long)]
        json: bool,
    },
    /// Preview unused images and optionally builder cache entries
    Prune {
        /// Delete the eligible entries
        #[arg(long)]
        apply: bool,
        /// Include the default builder cache
        #[arg(long)]
        builder: bool,
        /// Protect an external deployment by image config ID or exact alias
        #[arg(long, value_name = "IMAGE")]
        keep: Vec<String>,
    },
}

#[derive(Subcommand, serde::Serialize, serde::Deserialize)]
pub(crate) enum VolumeCommand {
    /// List standalone volumes
    Ls {
        #[arg(long)]
        json: bool,
    },
    /// Back up an unused volume to a new tar file or stdout
    Backup {
        name: String,
        #[arg(short, long)]
        #[serde(skip)]
        output: Option<PathBuf>,
    },
    /// Restore a backup to a new volume
    Restore {
        name: String,
        #[arg(short, long)]
        input: PathBuf,
    },
    /// Permanently delete a volume after removing every container that uses it
    Rm { name: String },
}

#[derive(Subcommand, serde::Serialize, serde::Deserialize)]
pub(crate) enum ImageCommand {
    /// List local images and tags
    Ls {
        #[arg(long)]
        json: bool,
    },
    /// Show image metadata as JSON
    Inspect { image: String },
    /// Remove a tag or an unused, untagged image by full ID
    Rm { image: String },
    /// Report unused, untagged runtime images older than ten minutes
    Prune {
        /// Delete eligible images. The default is a dry run
        #[arg(long)]
        apply: bool,
        /// Protect an external deployment by full image config ID or exact runtime alias (repeatable)
        #[arg(long, value_name = "IMAGE")]
        keep: Vec<String>,
    },
}

#[derive(Clone, Copy, Default, clap::ValueEnum, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Compression {
    #[default]
    Zstd,
    Gzip,
}

#[derive(Args, serde::Serialize, serde::Deserialize)]
pub struct BuildArgs {
    /// Build context directory
    #[arg(default_value = ".")]
    pub(crate) context: PathBuf,

    /// Dockerfile path (default: <context>/Dockerfile)
    #[arg(short = 'f', long = "file")]
    pub(crate) file: Option<PathBuf>,

    /// Target linux/amd64 or linux/arm64. Use a comma-separated list with --push alone
    #[arg(long)]
    pub(crate) platform: Option<String>,

    /// Target build stage
    #[arg(long)]
    pub(crate) target: Option<String>,

    /// Build argument KEY=VALUE or KEY to inherit from the caller (repeatable)
    #[arg(long = "build-arg", value_name = "ARG", value_parser = build_arg)]
    pub(crate) build_arg: Vec<(String, Option<String>)>,

    /// Local directory for FROM, COPY --from or RUN --mount=from (repeatable)
    #[arg(long = "build-context", value_name = "NAME=DIR", value_parser = build_context)]
    #[serde(default)]
    pub(crate) build_context: Vec<(String, PathBuf)>,

    /// Supply a RUN secret as id=NAME,src=FILE or id=NAME,env=VAR (repeatable)
    #[arg(long, value_name = "SPEC")]
    #[serde(skip)]
    pub(crate) secret: Vec<String>,

    // Only the caller resolves host paths and environment variables. Send
    // exactly the requested values across the private VM channel.
    #[arg(skip)]
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub(crate) secret_values: std::collections::BTreeMap<String, Vec<u8>>,

    /// Skip reading and saving cached step results, keeping base images available
    #[arg(long)]
    pub(crate) no_cache: bool,

    /// Compress new layers with this format. Base layers keep their original encoding
    #[arg(long, value_enum, default_value = "zstd")]
    #[serde(default)]
    pub(crate) compression: Compression,

    /// Re-resolve mutable base image tags
    #[arg(long)]
    pub(crate) pull: bool,

    /// Network mode for RUN: default or none
    #[arg(long, default_value = "default")]
    pub(crate) network: String,

    /// Tag the image locally or in exported metadata
    #[arg(short = 't', long)]
    pub(crate) tag: Option<String>,

    /// Load the image into the local runtime even when exporting or pushing
    #[arg(long)]
    pub(crate) load: bool,

    /// Export an OCI image layout into this directory
    #[arg(long)]
    pub(crate) oci: Option<PathBuf>,

    /// Export a Docker-save compatible archive to this file
    #[arg(long)]
    pub(crate) docker_tar: Option<PathBuf>,

    /// Export a release image bundle into this staging directory
    #[arg(long)]
    pub(crate) bundle: Option<PathBuf>,

    /// Override builder cache/store root
    #[arg(long)]
    pub(crate) store: Option<PathBuf>,

    /// Capture RUN output and report its tail on failure instead of streaming
    #[arg(long)]
    pub(crate) capture_output: bool,

    /// Per-RUN timeout in seconds (default 1800; 0 disables)
    #[arg(long = "run-timeout")]
    pub(crate) run_timeout_secs: Option<u64>,

    /// Push the image or index. COPY --link allows registry-side base layer reuse
    #[arg(long, value_name = "REGISTRY/NAME:TAG")]
    pub(crate) push: Option<String>,

    /// Fail if publishing would require downloading any base layer contents
    #[arg(long, requires = "push", conflicts_with_all = ["load", "oci", "docker_tar", "bundle"])]
    #[serde(default)]
    pub(crate) remote_only: bool,
}

#[derive(Args, serde::Serialize, serde::Deserialize)]
pub struct RunArgs {
    /// Select a Linux image platform (macOS also supports linux/amd64)
    #[arg(long)]
    pub(crate) platform: Option<String>,
    /// Leave the container running in the background
    #[arg(short, long)]
    pub(crate) detach: bool,
    /// Share published HTTP ports on the LAN with mDNS (attached mode only)
    #[arg(long, num_args=0..=1, require_equals=true, conflicts_with = "detach")]
    #[serde(skip)]
    pub(crate) mdns: Option<Option<std::net::Ipv4Addr>>,
    /// Remove the container after it exits
    #[arg(long, conflicts_with = "detach")]
    pub(crate) rm: bool,
    /// Record a one-shot command result independently of the Linux supervisor
    #[arg(long, conflicts_with = "rm")]
    #[serde(default)]
    pub(crate) job: bool,
    /// Restart a detached service after exit
    #[arg(long, requires = "detach", conflicts_with = "job", value_parser = ["always", "unless-stopped", "on-failure"])]
    #[serde(default)]
    pub(crate) restart: Option<String>,
    /// Assign a container name
    #[arg(long)]
    pub(crate) name: Option<String>,
    /// Set a container label, for example dev.roka.domain=api.shop
    #[arg(short = 'l', long = "label", value_name = "KEY=VALUE")]
    #[serde(default)]
    pub(crate) labels: Vec<String>,
    /// Hostname inside the container (use --network-alias for peer DNS)
    #[arg(long)]
    #[serde(default)]
    pub(crate) hostname: Option<String>,
    /// Forward a loopback port, TCP by default or UDP on Linux (repeatable)
    #[arg(short,long,value_name="HOST:CONTAINER[/tcp|udp]",value_parser=port)]
    pub(crate) publish: Vec<Publication>,
    /// Set an environment variable or inherit it by name
    #[arg(short, long, value_name = "KEY[=VALUE]")]
    pub(crate) env: Vec<String>,
    /// Read KEY=VALUE lines before applying -e (repeatable)
    #[arg(long, value_name = "FILE")]
    #[serde(skip)]
    pub(crate) env_file: Vec<PathBuf>,
    /// Join a named bridge with service DNS
    #[arg(long)]
    #[serde(default)]
    pub(crate) network: Option<String>,
    /// Additional DNS name on the named bridge (repeatable)
    #[arg(long, requires = "network")]
    #[serde(default)]
    pub(crate) network_alias: Vec<String>,
    /// Mount a named volume or a permitted absolute host directory
    #[arg(short, long, value_name = "SOURCE:/TARGET[:ro|rw]")]
    #[serde(default)]
    pub(crate) volume: Vec<String>,
    /// Override the executable. An empty value clears the entrypoint
    #[arg(long)]
    #[serde(default)]
    pub(crate) entrypoint: Option<String>,
    /// Set the absolute working directory inside the container
    #[arg(short, long)]
    #[serde(default)]
    pub(crate) workdir: Option<String>,
    /// Limit the number of processes
    #[arg(long)]
    #[serde(default)]
    pub(crate) pids_limit: Option<String>,
    /// Override the image user
    #[arg(short, long)]
    pub(crate) user: Option<String>,
    /// Limit memory, e.g. 512m
    #[arg(short, long)]
    pub(crate) memory: Option<String>,
    /// Limit total memory plus swap. Set equal to --memory to disable swap
    #[arg(long, requires = "memory")]
    #[serde(default)]
    pub(crate) memory_swap: Option<String>,
    /// Limit the number of CPUs, e.g. 0.5
    #[arg(long)]
    pub(crate) cpus: Option<String>,
    /// Make the container root filesystem read-only
    #[arg(long)]
    pub(crate) read_only: bool,
    /// Local image ID or registry reference
    pub(crate) image: String,
    /// Override the image command and its arguments
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub(crate) command: Vec<String>,
}

impl Command {
    pub(crate) fn session(&self) -> Option<(bool, bool)> {
        match self {
            Self::Exec {
                interactive,
                tty,
                stream,
                ..
            } if *interactive || *tty || *stream => Some((*interactive, *tty)),
            _ => None,
        }
    }
}

// Resolve on the client before a build is sent to the Linux VM. Leaving
// an unset variable out lets the Dockerfile supply its default.
fn build_arg(raw: &str) -> Result<(String, Option<String>), String> {
    let (key, value) = match raw.split_once('=') {
        Some((key, value)) => (key, Some(value.to_owned())),
        None => (raw, std::env::var(raw).ok()),
    };
    if key.is_empty() || key.contains(char::is_whitespace) {
        return Err("expected KEY or KEY=VALUE".into());
    }
    Ok((key.to_owned(), value))
}

fn build_context(raw: &str) -> Result<(String, PathBuf), String> {
    let Some((name, path)) = raw.split_once('=') else {
        return Err("expected NAME=DIR".into());
    };
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
        || path.is_empty()
    {
        return Err("expected NAME=DIR".into());
    }
    Ok((name.to_owned(), path.into()))
}

impl BuildArgs {
    pub(crate) fn resolve_secrets(&mut self) -> std::io::Result<()> {
        use std::io::{Error, Read};
        use std::os::unix::ffi::OsStringExt;
        const LIMIT: u64 = 16 * 1024 * 1024;
        for spec in self.secret.drain(..) {
            let invalid = || Error::other("--secret expects id=NAME,src=FILE or id=NAME,env=VAR");
            let (mut kind, mut id, mut source, mut env) = (None, None, None, None);
            for item in spec.split(',') {
                let (key, value) = item.split_once('=').ok_or_else(invalid)?;
                if value.is_empty() {
                    return Err(invalid());
                }
                match key {
                    "type" if kind.is_none() && matches!(value, "env" | "file") => {
                        kind = Some(value)
                    }
                    "id" if id.is_none() => id = Some(value),
                    "src" | "source" if source.is_none() => source = Some(value),
                    "env" if env.is_none() => env = Some(value),
                    _ => return Err(invalid()),
                }
            }
            let id = id
                .filter(|s| !matches!(*s, "." | "..") && !s.contains(['/', '=']))
                .ok_or_else(invalid)?;
            if self.secret_values.contains_key(id) {
                return Err(Error::other(format!("duplicate --secret id '{id}'")));
            }
            if env.is_some() && (source.is_some() || kind == Some("file")) {
                return Err(invalid());
            }
            let env = match kind {
                Some("env") => Some(env.or(source).unwrap_or(id)),
                None if source.is_none() && env.is_none() && std::env::var_os(id).is_some() => {
                    Some(id)
                }
                _ => env,
            };
            let bytes = if let Some(name) = env {
                std::env::var_os(name)
                    .ok_or_else(|| {
                        Error::other(format!("missing environment variable for secret '{id}'"))
                    })?
                    .into_vec()
            } else {
                let path = source.unwrap_or(id);
                let mut bytes = Vec::new();
                std::fs::File::open(path)
                    .and_then(|file| file.take(LIMIT + 1).read_to_end(&mut bytes))
                    .map_err(|e| Error::other(format!("read build secret '{id}': {e}")))?;
                bytes
            };
            if bytes.len() as u64 > LIMIT {
                return Err(Error::other(format!("build secret '{id}' exceeds 16 MiB")));
            }
            self.secret_values.insert(id.to_owned(), bytes);
        }
        Ok(())
    }
}

impl RunArgs {
    // Resolve local paths and inherited values before crossing the VM boundary.
    pub(crate) fn resolve_env(&mut self) -> std::io::Result<()> {
        use std::io::Error;
        let mut entries = Vec::new();
        for path in self.env_file.drain(..) {
            let text = std::fs::read_to_string(&path)
                .map_err(|e| Error::other(format!("{}: {e}", path.display())))?;
            for (index, line) in text.lines().enumerate() {
                let line = line.trim_start();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                if !line
                    .split_once('=')
                    .is_some_and(|(key, _)| !key.is_empty() && !key.contains(char::is_whitespace))
                {
                    return Err(Error::other(format!(
                        "{}:{}: expected KEY=VALUE",
                        path.display(),
                        index + 1
                    )));
                }
                entries.push(line.to_owned());
            }
        }
        for mut pair in self.env.drain(..) {
            if !pair.contains('=') {
                let value = std::env::var(&pair)
                    .map_err(|_| Error::other(format!("missing environment variable {pair}")))?;
                pair.push('=');
                pair.push_str(&value);
            }
            entries.push(pair);
        }
        self.env = entries;
        Ok(())
    }
}

// TCP stays a two-element pair on the VM wire for existing guest clients.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Publication(
    pub u16,
    pub u16,
    #[serde(default, skip_serializing_if = "PortProtocol::is_tcp")] pub PortProtocol,
);

fn port(value: &str) -> std::result::Result<Publication, String> {
    let (value, protocol) = match value.split_once('/') {
        None => (value, PortProtocol::Tcp),
        Some((value, "tcp")) => (value, PortProtocol::Tcp),
        Some((value, "udp")) => (value, PortProtocol::Udp),
        _ => return Err("expected /tcp or /udp".into()),
    };
    let parse = |s: &str| {
        s.parse::<u16>()
            .ok()
            .filter(|n| *n != 0)
            .ok_or("expected port 1-65535")
    };
    let (host, target) = value.split_once(':').ok_or("expected HOST:CONTAINER")?;
    Ok(Publication(parse(host)?, parse(target)?, protocol))
}

#[test]
fn publish_requires_two_nonzero_ports_and_a_known_protocol() {
    assert_eq!(
        port("8080:80").unwrap(),
        Publication(8080, 80, PortProtocol::Tcp)
    );
    assert_eq!(
        port("8080:80/tcp").unwrap(),
        Publication(8080, 80, PortProtocol::Tcp)
    );
    assert_eq!(
        port("5353:53/udp").unwrap(),
        Publication(5353, 53, PortProtocol::Udp)
    );
    for bad in [
        "0:80",
        "80:65536",
        "-1:40",
        "9000",
        "1:2:3",
        "8080:80/sctp",
        "8080:80/udp/tcp",
    ] {
        assert!(port(bad).is_err())
    }
}

#[test]
fn vm_wire_keeps_tcp_pairs_and_distinguishes_udp() {
    for (value, spec) in [
        (r#"[18081,8080]"#, "18081:8080"),
        (r#"[18081,8080,"udp"]"#, "18081:8080/udp"),
    ] {
        assert_eq!(
            serde_json::from_str::<Publication>(value).unwrap(),
            port(spec).unwrap()
        );
        assert_eq!(serde_json::to_string(&port(spec).unwrap()).unwrap(), value);
    }
}

#[test]
fn guest_preserves_the_original_list_request() {
    let cmd: Command = serde_json::from_str(r#"{"Ps":{"all":true}}"#).unwrap();
    assert!(matches!(
        cmd,
        Command::Ps {
            all: true,
            json: false
        }
    ));
}
