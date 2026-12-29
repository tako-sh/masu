use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Instant;

use clap::Args;
use masu_builder::{
    BuildOptions, NetworkMode, Platform, Result, build, export_bundle, export_docker_archive,
    export_oci_layout,
};

#[derive(Args)]
pub struct BuildArgs {
    /// Build context directory
    #[arg(default_value = ".")]
    context: PathBuf,

    /// Dockerfile path (default: <context>/Dockerfile)
    #[arg(short = 'f', long = "file")]
    file: Option<PathBuf>,

    /// Target platform: linux/amd64 or linux/arm64
    #[arg(long)]
    platform: Option<String>,

    /// Target build stage
    #[arg(long)]
    target: Option<String>,

    /// Build argument KEY=VALUE (repeatable)
    #[arg(long = "build-arg")]
    build_arg: Vec<String>,

    /// Skip reading and saving cached step results, keeping base images available
    #[arg(long)]
    no_cache: bool,

    /// Re-resolve mutable base image tags
    #[arg(long)]
    pull: bool,

    /// Network mode for RUN: default or none
    #[arg(long, default_value = "default")]
    network: String,

    /// Tag the image locally or in exported metadata
    #[arg(short = 't', long)]
    tag: Option<String>,

    /// Load the image into the local runtime even when exporting or pushing
    #[arg(long)]
    load: bool,

    /// Export an OCI image layout into this directory
    #[arg(long)]
    oci: Option<PathBuf>,

    /// Export a Docker-save compatible archive to this file
    #[arg(long)]
    docker_tar: Option<PathBuf>,

    /// Export a release image bundle into this staging directory
    #[arg(long)]
    bundle: Option<PathBuf>,

    /// Override builder cache/store root
    #[arg(long)]
    store: Option<PathBuf>,

    /// Capture RUN output and report its tail on failure instead of streaming
    #[arg(long)]
    capture_output: bool,

    /// Per-RUN timeout in seconds (default 1800; 0 disables)
    #[arg(long = "run-timeout")]
    run_timeout_secs: Option<u64>,

    /// Push the built image to a tagged registry repository
    #[arg(long, value_name = "REGISTRY/NAME:TAG")]
    push: Option<String>,
}

pub async fn run(args: BuildArgs) -> Result<()> {
    let load = args.load
        || (args.oci.is_none()
            && args.docker_tar.is_none()
            && args.bundle.is_none()
            && args.push.is_none());
    let tag = args
        .tag
        .as_deref()
        .map(masu_builder::ImageRef::parse)
        .transpose()?;
    if tag.as_ref().is_some_and(|r| r.digest.is_some()) {
        return Err("A build tag cannot include a digest".into());
    }
    let mut build_args = BTreeMap::new();
    for entry in &args.build_arg {
        let (key, value) = entry
            .split_once('=')
            .ok_or_else(|| masu_builder::BuildError::new("--build-arg expects KEY=VALUE"))?;
        if key.is_empty() {
            return Err(masu_builder::BuildError::new(
                "--build-arg has an empty name",
            ));
        }
        build_args.insert(key.to_string(), value.to_string());
    }
    let platform = match &args.platform {
        Some(raw) => Platform::parse(raw)?,
        None => Platform::host(),
    };
    let network = match args.network.as_str() {
        "default" => NetworkMode::Default,
        "none" => NetworkMode::None,
        other => {
            return Err(masu_builder::BuildError::new(format!(
                "unsupported --network value '{other}'"
            )));
        }
    };
    let mut opts = BuildOptions::new(&args.context);
    opts.dockerfile = args.file.clone();
    opts.platform = platform;
    opts.target = args.target.clone();
    opts.build_args = build_args;
    opts.no_cache = args.no_cache;
    opts.pull = args.pull;
    opts.network = network;
    opts.store = args.store.clone();
    opts.capture_output = args.capture_output;
    if let Some(seconds) = args.run_timeout_secs {
        opts.run_timeout_secs = seconds;
    }
    let started = Instant::now();
    let image = build(opts).await?;
    let elapsed = started.elapsed();
    if let Some(dir) = &args.oci {
        let tag = args.tag.clone().unwrap_or_else(|| "masu:local".into());
        export_oci_layout(&image, dir, &tag)?;
    }
    if let Some(path) = &args.docker_tar {
        let tags: Vec<String> = args.tag.clone().into_iter().collect();
        export_docker_archive(&image, path, &tags)?;
    }
    if let Some(dir) = &args.bundle {
        export_bundle(&image, dir)?;
    }
    if load {
        let tmp = tempfile::tempdir()?;
        let path = export_bundle(&image, tmp.path())?;
        let id = masu_oci::client::import_archive(&path, &image.config_id).await
            .map_err(|e| format!("loading image: {e}. Check masu-runtime.service or use --oci DIR for a standalone export"))?;
        if let Some(tag) = tag {
            masu_oci::client::image_tag(&id, &masu_oci::client::local_tag(&tag.canonical_name()))
                .await?;
        }
    }
    let mut output_id = image.config_id.clone();
    if let Some(repository) = &args.push {
        let reference = masu_builder::ImageRef::parse(repository)?;
        output_id = masu_builder::push_images(std::slice::from_ref(&image), &reference).await?;
        eprintln!(
            "pushed {}@{}",
            repository
                .rsplit_once(':')
                .map_or(repository.as_str(), |(name, _)| name),
            output_id
        );
    }
    eprintln!(
        "built {} ({} layers, {} bytes) in {:.2}s",
        image.config_id,
        image.layers.len(),
        image.layers.iter().map(|l| l.size).sum::<u64>(),
        elapsed.as_secs_f64()
    );
    println!("{output_id}");
    Ok(())
}
