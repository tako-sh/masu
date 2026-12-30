use std::collections::BTreeMap;
use std::time::Instant;

use crate::cli::BuildArgs;
use roka_builder::{
    BuildOptions, ImageRef, NetworkMode, Platform, Result, build, build_and_push,
    build_and_push_platforms, export_bundle, export_docker_archive, export_oci_layout,
};

pub async fn run(args: BuildArgs) -> Result<()> {
    let destination = args.push.as_deref().map(ImageRef::parse).transpose()?;
    if destination
        .as_ref()
        .is_some_and(|reference| reference.digest.is_some())
    {
        return Err("registry push requires a tagged repository".into());
    }
    let export = args.oci.is_some() || args.docker_tar.is_some() || args.bundle.is_some();
    let load = args.load || (!export && destination.is_none());
    let tag = args
        .tag
        .as_deref()
        .map(roka_builder::ImageRef::parse)
        .transpose()?;
    if tag.as_ref().is_some_and(|r| r.digest.is_some()) {
        return Err("A build tag cannot include a digest".into());
    }
    let mut build_args = BTreeMap::new();
    for entry in &args.build_arg {
        let (key, value) = entry
            .split_once('=')
            .ok_or_else(|| roka_builder::BuildError::new("--build-arg expects KEY=VALUE"))?;
        if key.is_empty() {
            return Err(roka_builder::BuildError::new(
                "--build-arg has an empty name",
            ));
        }
        build_args.insert(key.to_string(), value.to_string());
    }
    let platforms = match &args.platform {
        Some(raw) => raw
            .split(',')
            .map(|item| Platform::parse(item.trim()))
            .collect::<Result<Vec<_>>>()?,
        None => vec![Platform::host()],
    };
    let network = match args.network.as_str() {
        "default" => NetworkMode::Default,
        "none" => NetworkMode::None,
        other => {
            return Err(roka_builder::BuildError::new(format!(
                "unsupported --network value '{other}'"
            )));
        }
    };
    let mut opts = BuildOptions::new(&args.context);
    opts.dockerfile = args.file.clone();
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
    if platforms.len() > 1 {
        let Some(reference) = destination.as_ref().filter(|_| !load && !export) else {
            return Err("multiple platforms require --push without --load or local exports".into());
        };
        let digest = build_and_push_platforms(opts, &platforms, reference).await?;
        eprintln!(
            "pushed {}/{}@{} ({} platforms) in {:.2}s",
            reference.registry,
            reference.repository,
            digest,
            platforms.len(),
            started.elapsed().as_secs_f64()
        );
        println!("{digest}");
        return Ok(());
    }
    opts.platform = platforms.into_iter().next().expect("one platform");
    if let Some(reference) = &destination
        && !load
        && !export
    {
        let pushed = build_and_push(opts, reference).await?;
        report(
            &pushed.config_id,
            &pushed.layers,
            Some((reference, pushed.manifest_digest)),
            started,
        );
        return Ok(());
    }
    let image = build(opts).await?;
    if let Some(dir) = &args.oci {
        let tag = args.tag.clone().unwrap_or_else(|| "roka:local".into());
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
        use roka_oci::client;
        let name = tag.map(|tag| client::local_tag(&tag.canonical_name()));
        let loading = |e: String| {
            format!(
                "loading image: {e}. Check roka-runtime.service or use --oci DIR for a standalone export"
            )
        };
        // The immutable config digest covers both configuration and ordered
        // layer diff IDs. Never skip admission for an unknown image.
        if !client::reuse_image(&image.config_id, name.as_deref())
            .await
            .map_err(loading)?
        {
            let (layout, manifest) = image.runtime_layout()?;
            let id = client::import_layout(layout.path(), &manifest, &image.config_id)
                .await
                .map_err(loading)?;
            if let Some(name) = name {
                client::image_tag(&id, &name).await?;
            }
        }
    }
    let pushed = if let Some(reference) = &destination {
        let digest = roka_builder::push_images(std::slice::from_ref(&image), reference).await?;
        Some((reference, digest))
    } else {
        None
    };
    report(&image.config_id, &image.layers, pushed, started);
    Ok(())
}

fn report(
    config_id: &str,
    layers: &[roka_builder::Layer],
    pushed: Option<(&ImageRef, String)>,
    started: Instant,
) {
    let output_id = if let Some((reference, digest)) = &pushed {
        eprintln!(
            "pushed {}/{}@{}",
            reference.registry, reference.repository, digest
        );
        digest.as_str()
    } else {
        config_id
    };
    eprintln!(
        "built {config_id} ({} layers, {} bytes) in {:.2}s",
        layers.len(),
        layers.iter().map(|l| l.size).sum::<u64>(),
        started.elapsed().as_secs_f64()
    );
    println!("{output_id}");
}
