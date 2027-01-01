use super::{Plan, PlannedService, Result, client};
use crate::{Build, build::architecture};
use roka_builder::{BuildOptions, BuiltImage, ImageRef, NamedBaseImage, NetworkMode, Platform};
use std::{collections::BTreeMap, fs};

fn supported(build: &Build, platform: &Platform) -> Result<()> {
    if !build.platforms.is_empty()
        && !build
            .platforms
            .iter()
            .any(|p| architecture(p).ok() == Some(&platform.arch))
    {
        return Err(format!("build.platforms does not include {platform}").into());
    }
    Ok(())
}

async fn build_one(
    build: &Build,
    platform: &Platform,
    inputs: &BTreeMap<&str, BuiltImage>,
) -> Result<BuiltImage> {
    supported(build, platform)?;
    let mut opts = BuildOptions::new(&build.context);
    opts.platform = platform.clone();
    opts.dockerfile = build.dockerfile.clone();
    opts.target = build.target.clone();
    opts.build_args = build.args.clone();
    opts.labels = build.labels.clone();
    opts.named_contexts = build.additional_contexts.clone();
    opts.no_cache = build.no_cache;
    opts.pull = build.pull;
    opts.capture_output = true;
    if build.network == "none" {
        opts.network = NetworkMode::None;
    }

    // All generated files live outside COPY roots and outlive the async build.
    let stage = tempfile::tempdir().map_err(|e| e.to_string())?;
    let dir = stage.path().canonicalize().map_err(|e| e.to_string())?;
    if build.dockerfile_inline.is_some()
        || !build.secrets.is_empty()
        || !build.service_contexts.is_empty()
    {
        for root in std::iter::once(&build.context).chain(build.additional_contexts.values()) {
            if dir.starts_with(root.canonicalize().map_err(|e| e.to_string())?) {
                return Err("choose TMPDIR outside the build contexts".into());
            }
        }
    }
    if let Some(inline) = &build.dockerfile_inline {
        let path = dir.join("Dockerfile");
        fs::write(&path, inline).map_err(|e| e.to_string())?;
        opts.dockerfile = Some(path);
    }
    for (index, (id, secret)) in build.secrets.iter().enumerate() {
        let path = dir.join(format!("secret-{index}"));
        fs::write(&path, secret.read()?).map_err(|e| e.to_string())?;
        opts.secrets.insert(id.clone(), path);
    }
    for (index, (key, source)) in build.service_contexts.iter().enumerate() {
        let image = &inputs[source.as_str()];
        let path = dir.join(format!("root-{index}"));
        image.materialize_rootfs(&path).map_err(|e| e.to_string())?;
        opts.named_contexts.insert(key.clone(), path);
        opts.named_context_bases.insert(
            key.clone(),
            NamedBaseImage {
                config: image.config.clone(),
                layers: image.layers.clone(),
            },
        );
    }
    roka_builder::build(opts)
        .await
        .map_err(|e| e.to_string().into())
}

impl Plan {
    /// Build a service and its image inputs for a target machine without launching
    /// tasks or requiring a supervisor. The caller can export the resulting OCI image.
    pub async fn build_for(&self, name: &str, platform: Platform) -> Result<BuiltImage> {
        let mut images = BTreeMap::new();
        for target in self.build_order([name])? {
            let spec = self.build_spec(target).unwrap();
            let image = build_one(spec, &platform, &images)
                .await
                .map_err(|e| format!("building {target} for {platform}: {e}"))?;
            images.insert(target, image);
        }
        images.remove(name).ok_or_else(|| "no build result".into())
    }

    /// Build all declared platforms, keeping separate immutable image identities.
    pub async fn build_images(&self, name: &str) -> Result<Vec<BuiltImage>> {
        let build = self
            .build_spec(name)
            .ok_or("service has no build context")?;
        let platforms = if build.platforms.is_empty() {
            vec![
                self.service(name)
                    .map(PlannedService::platform)
                    .transpose()?
                    .unwrap_or_default(),
            ]
        } else {
            build
                .platforms
                .iter()
                .map(|v| Platform::parse(v))
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|e| e.to_string())?
        };
        let mut images = Vec::new();
        for platform in platforms {
            images.push(self.build_for(name, platform).await?);
        }
        Ok(images)
    }

    /// Push a manifest or a multi-platform image index for each buildable service.
    pub async fn build_and_push(&self) -> Result<BTreeMap<String, String>> {
        let mut digests = BTreeMap::new();
        for s in self
            .services
            .iter()
            .filter(|s| s.build.is_some() && s.explicit_image)
        {
            let reference = ImageRef::parse(&s.reference()?).map_err(|e| e.to_string())?;
            let images = self.build_images(&s.name).await?;
            let digest = roka_builder::push_images(&images, &reference)
                .await
                .map_err(|e| e.to_string())?;
            digests.insert(s.name.clone(), digest);
        }
        if digests.is_empty() {
            return Err("build --push requires an explicit image name".into());
        }
        Ok(digests)
    }

    /// Build and locally tag the service platform. Use build_and_push or
    /// build_images to retain a multi-platform result.
    pub async fn build(&self) -> Result<()> {
        let _lock = self.lock().await?;
        for s in self.services.iter().filter(|s| s.build.is_some()) {
            self.build_local(s).await?;
        }
        Ok(())
    }

    pub(super) async fn build_local(&self, service: &PlannedService) -> Result<String> {
        let tag = client::local_tag(&service.reference()?);
        let image = self.build_for(&service.name, service.platform()?).await?;
        if !client::reuse_image(&image.config_id, Some(&tag)).await? {
            let (layout, manifest) = image.runtime_layout().map_err(|e| e.to_string())?;
            let id = client::import_layout(layout.path(), &manifest, &image.config_id).await?;
            client::image_tag(&id, &tag).await?;
        }
        Ok(image.config_id)
    }
}

impl PlannedService {
    fn platform(&self) -> Result<Platform> {
        self.platform
            .as_deref()
            .map(Platform::parse)
            .transpose()
            .map(|p| p.unwrap_or_default())
            .map_err(|e| e.to_string().into())
    }
}
