use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::json;

use super::{
    BuiltImage, PreparedImage, PushedImage, RemoteBase, base_config, finish_image, scratch_config,
    start_build,
};
use crate::registry::{BaseImage, RegistryClient, validate_destination};
use crate::store::CacheKind;
use crate::{BuildError, ImageRef, LayerBuilder, LayerCompression, Platform, Result, Store};

/// Assemble an image from independent layers without executing a Dockerfile.
///
/// Each layer is built against an empty filesystem, like `COPY --link`. Later
/// layers can overwrite earlier files. A registry base contributes its existing
/// layers, history and runtime configuration. No base commands are executed.
///
/// ```no_run
/// use roka_builder::{ImageBuilder, LayerBuilder, LayerCompression, Result, export_oci_layout};
///
/// # async fn example() -> Result<()> {
/// let image = ImageBuilder::new()
///     .layer(LayerBuilder::new().file("bin/service", "/service", 0o755))
///     .layer(LayerBuilder::new().data("/config.json", b"{}", 0o644))
///     .entrypoint(["/service"])
///     .cmd(["--config", "/config.json"])
///     .compression(LayerCompression::Gzip)
///     .build().await?;
/// export_oci_layout(&image, "out".as_ref(), "service:v1")?;
/// # Ok(())
/// # }
/// ```
#[derive(Clone, Debug, Default)]
#[must_use]
pub struct ImageBuilder {
    base: Option<ImageRef>,
    layers: Vec<LayerBuilder>,
    platform: Platform,
    store: Option<PathBuf>,
    compression: LayerCompression,
    pull: bool,
    no_cache: bool,
    remote_only: bool,
    entrypoint: Option<Vec<String>>,
    cmd: Option<Vec<String>>,
    env: BTreeMap<String, String>,
    labels: BTreeMap<String, String>,
}

impl ImageBuilder {
    /// Start from scratch for the host platform.
    pub fn new() -> Self {
        Self::default()
    }

    /// Inherit the layers and configuration of a registry image.
    pub fn base(mut self, reference: ImageRef) -> Self {
        self.base = Some(reference);
        self
    }

    /// Append a filesystem layer. Inputs are read during the build.
    pub fn layer(mut self, layer: LayerBuilder) -> Self {
        self.layers.push(layer);
        self
    }

    /// Select the base platform and the platform declared by the resulting image.
    pub fn platform(mut self, platform: Platform) -> Self {
        self.platform = platform;
        self
    }

    /// Override the builder cache directory.
    pub fn store(mut self, root: impl Into<PathBuf>) -> Self {
        self.store = Some(root.into());
        self
    }

    /// Set the compression for new layers. Defaults to zstd.
    pub fn compression(mut self, compression: LayerCompression) -> Self {
        self.compression = compression;
        self
    }

    /// Re-resolve cached base tags.
    pub fn pull(mut self, enabled: bool) -> Self {
        self.pull = enabled;
        self
    }

    /// Skip reading and writing cached layer results.
    pub fn no_cache(mut self, enabled: bool) -> Self {
        self.no_cache = enabled;
        self
    }

    /// Require registry-side reuse of all base layers. Only valid with [Self::push].
    pub fn remote_only(mut self, enabled: bool) -> Self {
        self.remote_only = enabled;
        self
    }

    /// Set the executable and its fixed arguments. Clears any inherited command.
    pub fn entrypoint(mut self, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.entrypoint = Some(args.into_iter().map(Into::into).collect());
        self
    }

    /// Set the default command or arguments, in exec form.
    pub fn cmd(mut self, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.cmd = Some(args.into_iter().map(Into::into).collect());
        self
    }

    /// Set or replace an environment variable.
    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.insert(key.into(), value.into());
        self
    }

    /// Set or replace an image label.
    pub fn label(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.labels.insert(key.into(), value.into());
        self
    }

    /// Build a complete local image for export or [crate::push_images].
    pub async fn build(self) -> Result<BuiltImage> {
        Ok(self.prepare(false).await?.image)
    }

    /// Publish directly, reusing registry-side base blobs where possible.
    pub async fn push(self, destination: &ImageRef) -> Result<PushedImage> {
        validate_destination(destination)?;
        self.prepare(true).await?.push(destination).await
    }

    async fn prepare(self, push_only: bool) -> Result<PreparedImage> {
        for key in self.env.keys() {
            if key.is_empty() || key.contains(['=', '\0']) {
                return Err(BuildError::new(format!("invalid environment name {key:?}")));
            }
        }
        if self
            .entrypoint
            .iter()
            .chain(&self.cmd)
            .flatten()
            .chain(self.env.values())
            .any(|s| s.contains('\0'))
        {
            return Err(BuildError::new(
                "image arguments and environment variables cannot contain NUL",
            ));
        }
        let store = start_build(self.store.as_deref(), self.remote_only, push_only)?;
        crate::store::ensure_free_space(store.root(), "image builder cache")?;
        let base = if let Some(reference) = &self.base {
            let registry = RegistryClient::new(store.clone())?;
            Some(
                registry
                    .pull(
                        reference,
                        self.platform.clone(),
                        self.pull,
                        CacheKind::Runtime,
                        push_only,
                    )
                    .await?,
            )
        } else {
            None
        };
        tokio::task::spawn_blocking(move || self.assemble(store, base, push_only))
            .await
            .map_err(|e| BuildError::new(format!("image builder task failed: {e}")))?
    }

    fn assemble(
        self,
        store: Store,
        base: Option<BaseImage>,
        push_only: bool,
    ) -> Result<PreparedImage> {
        let (mut config, mut history, mut layers, remote) = match base {
            Some(base) => {
                let (config, history) = base_config(&base.config);
                let remote = push_only.then_some(RemoteBase {
                    reference: base.reference,
                    layer_count: base.layers.len(),
                    remote_only: self.remote_only,
                });
                (config, history, base.layers, remote)
            }
            None => (scratch_config(), Vec::new(), Vec::new(), None),
        };
        if let Some(entrypoint) = self.entrypoint {
            config.insert("Entrypoint".into(), json!(entrypoint));
            config.remove("Cmd");
        }
        if let Some(cmd) = self.cmd {
            config.insert("Cmd".into(), json!(cmd));
        }
        if !self.env.is_empty() {
            super::set_env(&mut config, self.env);
        }
        for (index, layer) in self.layers.into_iter().enumerate() {
            layers.push(
                layer
                    .build(&store, self.compression, self.no_cache)
                    .map_err(|e| e.context(format!("layer {}", index + 1)))?,
            );
            history.push(json!({"created_by": "LAYER (roka-builder)", "empty_layer": false}));
        }
        let image = finish_image(store, self.platform, config, history, layers, self.labels)?;
        image.store.retain_output(&image.layers)?;
        Ok(PreparedImage { image, remote })
    }
}
