use std::collections::BTreeMap;
use std::time::Instant;

use crate::cli::BuildArgs;
use masu_builder::{
    BuildOptions, NetworkMode, Platform, Result, build, export_bundle, export_docker_archive,
    export_oci_layout,
};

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
        use masu_oci::client;
        let name = tag.map(|tag| client::local_tag(&tag.canonical_name()));
        let loading = |e: String| {
            format!(
                "loading image: {e}. Check masu-runtime.service or use --oci DIR for a standalone export"
            )
        };
        // The immutable config digest covers both configuration and ordered
        // layer diff IDs. Never skip admission for an unknown image.
        if !client::reuse_image(&image.config_id, name.as_deref())
            .await
            .map_err(loading)?
        {
            let tmp = tempfile::tempdir()?;
            let path = export_bundle(&image, tmp.path())?;
            let id = client::import_archive(&path, &image.config_id)
                .await
                .map_err(loading)?;
            if let Some(name) = name {
                client::image_tag(&id, &name).await?;
            }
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
