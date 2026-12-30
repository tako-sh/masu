#[cfg(target_os = "macos")]
use crate::machine;
use clap::{Args, Parser, Subcommand};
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
    /// Control the shared Linux VM
    #[cfg(target_os = "macos")]
    Machine {
        #[arg(value_enum)]
        action: machine::Action,
    },
    /// Build an image from a Dockerfile
    Build(BuildArgs),
    /// Download an image into the local runtime
    Pull { image: String },
    /// Manage local runtime images
    #[command(subcommand)]
    Image(ImageCommand),
    /// Create and start a container
    Run(RunArgs),
    /// List running containers
    Ps {
        /// Include stopped containers
        #[arg(short, long)]
        all: bool,
    },
    /// Show the state of a container
    Inspect { container: String },
    /// Print the container's retained output
    Logs { container: String },
    /// Run a non-interactive command (15 s timeout, 64 KiB per output stream)
    Exec {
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
pub(crate) enum ImageCommand {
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

    /// Build argument KEY=VALUE (repeatable)
    #[arg(long = "build-arg")]
    pub(crate) build_arg: Vec<String>,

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
    /// Leave the container running in the background
    #[arg(short, long)]
    pub(crate) detach: bool,
    /// Remove the container after it exits
    #[arg(long, conflicts_with = "detach")]
    pub(crate) rm: bool,
    /// Assign a container name
    #[arg(long)]
    pub(crate) name: Option<String>,
    /// Forward a loopback TCP port (repeatable)
    #[arg(short,long,value_name="HOST:CONTAINER",value_parser=port)]
    pub(crate) publish: Vec<(u16, u16)>,
    /// Set an environment variable or inherit it by name
    #[arg(short, long, value_name = "KEY[=VALUE]")]
    pub(crate) env: Vec<String>,
    /// Override the image user
    #[arg(short, long)]
    pub(crate) user: Option<String>,
    /// Limit memory, e.g. 512m
    #[arg(short, long)]
    pub(crate) memory: Option<String>,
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

fn port(value: &str) -> std::result::Result<(u16, u16), String> {
    let parse = |s: &str| {
        s.parse::<u16>()
            .ok()
            .filter(|n| *n != 0)
            .ok_or("expected TCP port 1-65535")
    };
    let (host, target) = value.split_once(':').ok_or("expected HOST:CONTAINER")?;
    Ok((parse(host)?, parse(target)?))
}

#[test]
fn publish_requires_two_nonzero_tcp_ports() {
    assert_eq!(port("8080:80").unwrap(), (8080, 80));
    for bad in ["0:80", "80:65536", "-1:40", "9000", "1:2:3"] {
        assert!(port(bad).is_err())
    }
}
