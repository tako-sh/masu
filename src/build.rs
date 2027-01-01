use std::path::Path;
use std::time::Instant;

use crate::cli::{BuildArgs, Compression};
use roka_builder::{
    BuildOptions, ImageRef, LayerCompression, NetworkMode, Platform, Result, build, build_and_push,
    build_and_push_platforms, export_bundle, export_docker_archive, export_oci_layout,
};

// Invoked on the independent target worker. The layout stays pinned until
// the runtime finishes reading it. All failures use normal final import.
#[cfg(feature = "guest")]
pub(crate) fn prepare_runtime(image: &roka_builder::BuiltImage, cwd: &str, clean: bool) {
    if let Ok((layout, pin)) = image.runtime_layout()
        && let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
    {
        let _ = runtime.block_on(roka_oci::client::prestage(layout.path(), pin, cwd, clean));
    }
}

pub async fn run(mut args: BuildArgs) -> Result<()> {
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
    args.resolve_secrets()?;
    for (name, path) in args.build_context {
        if opts
            .named_contexts
            .insert(name.clone(), path.canonicalize()?)
            .is_some()
        {
            return Err(format!("duplicate --build-context '{name}'").into());
        }
    }
    // The namespace helper receives only paths. Keep the private directory
    // alive for all requested platforms and outside the COPY context.
    let secret_dir = if args.secret_values.is_empty() {
        None
    } else {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let temp = dir.path().canonicalize()?;
        if temp.starts_with(args.context.canonicalize()?)
            || opts
                .named_contexts
                .values()
                .any(|path| temp.starts_with(path))
        {
            return Err("set TMPDIR outside the build context when using --secret".into());
        }
        Some(dir)
    };
    if let Some(dir) = &secret_dir {
        for (index, (id, bytes)) in args.secret_values.into_iter().enumerate() {
            let path = dir.path().join(index.to_string());
            std::fs::write(&path, bytes)?;
            opts.secrets.insert(id, path);
        }
    }
    opts.dockerfile = args.file.clone();
    opts.target = args.target.clone();
    opts.build_args = args
        .build_arg
        .into_iter()
        .filter_map(|(name, value)| value.map(|v| (name, v)))
        .collect();
    opts.no_cache = args.no_cache;
    opts.compression = match args.compression {
        Compression::Zstd => LayerCompression::Zstd,
        Compression::Gzip => LayerCompression::Gzip,
    };
    opts.remote_only = args.remote_only;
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
    #[cfg(feature = "guest")]
    if load {
        roka_builder::prepare_local_image(prepare_runtime);
    }
    let image = build(opts).await?;
    // Check only successful local exports. New paths now exist, so canonicalize
    // can resolve symlinks and parent components without guessing.
    let warn_nested = |path: &Path| {
        if inside_context(&args.context, path) {
            eprintln!(
                "warning: {} is inside the build context. COPY . may include it on the next build. Export outside the context or exclude the output in .dockerignore.",
                path.display()
            );
        }
    };
    if let Some(dir) = &args.oci {
        let tag = args.tag.clone().unwrap_or_else(|| "roka:local".into());
        export_oci_layout(&image, dir, &tag)?;
        warn_nested(dir);
    }
    if let Some(path) = &args.docker_tar {
        let tags: Vec<String> = args.tag.clone().into_iter().collect();
        export_docker_archive(&image, path, &tags)?;
        warn_nested(path);
    }
    if let Some(dir) = &args.bundle {
        let bundle = export_bundle(&image, dir)?;
        warn_nested(&bundle);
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

fn inside_context(context: &Path, output: &Path) -> bool {
    match (context.canonicalize(), output.canonicalize()) {
        (Ok(root), Ok(path)) => path.starts_with(root),
        _ => false,
    }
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

#[cfg(test)]
mod tests {
    use super::inside_context;
    use std::fs;

    #[test]
    fn export_warning_resolves_directories_files_and_symlinked_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project");
        let sibling = tmp.path().join("project-out");
        fs::create_dir_all(project.join("out")).unwrap();
        fs::create_dir(&sibling).unwrap();
        fs::write(project.join("out/image.tar"), b"").unwrap();
        std::os::unix::fs::symlink(&project, sibling.join("alias")).unwrap();
        assert!(inside_context(&project, &project));
        assert!(inside_context(&project, &project.join("out")));
        assert!(inside_context(
            &project,
            &sibling.join("alias/out/image.tar")
        ));
        assert!(!inside_context(&project, &project.join("../project-out")));
        assert!(!inside_context(&project, &project.join("missing")));
    }
}
