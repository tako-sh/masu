//! A native, daemonless Linux image builder for Roka.
//!
//! The builder parses a Dockerfile, pulls base images directly from OCI
//! registries, executes RUN steps in Linux namespaces, writes content-addressed
//! layers, and exports OCI layouts, Docker archives or release bundles.
//! It has no Docker, BuildKit or daemon dependency.
//!
//! Applications embedding the Dockerfile builder can opt into rootless Linux
//! user mappings by calling [`enable_namespace_helper`] at the start of `main`.
//!
//! Use [`ImageBuilder`] and [`LayerBuilder`] to assemble images directly from
//! byte buffers, local files and directories. Both entry points support
//! [`LayerCompression`] for new layers and registry-side base layer reuse.
//!
//! Use [`build_and_push`] to publish directly or [`build_and_push_platforms`]
//! for an OCI index. Dockerfiles with metadata changes and `COPY --link`
//! can reuse base layers in the registry without downloading their contents.
//! For local exports, use [`build`] and optionally [`push_images`].
//!
//! ```no_run
//! use roka_builder::{BuildOptions, ImageRef, Result, build_and_push};
//!
//! # async fn publish() -> Result<()> {
//! let destination = ImageRef::parse("registry.example.com/team/service:v2")?;
//! let image = build_and_push(BuildOptions::new("."), &destination).await?;
//! println!("{}", image.manifest_digest);
//! # Ok(())
//! # }
//! ```

mod builder;
mod chmod;
mod copy;
mod copy_stream;
mod dockerfile;
mod dockerignore;
mod error;
mod exec;
mod layer;
mod layer_builder;
mod output;
mod plan;
mod platform;
mod reference;
mod registry;
mod remote_add;
mod store;
mod tarwrite;
mod unpack;

pub use builder::{
    BuildOptions, BuiltImage, ImageBuilder, NamedBaseImage, NetworkMode, PushedImage, build,
    build_and_push, build_and_push_platforms, enable_namespace_helper, helper_main, load_ignore,
};
pub use builder::{enable_guest_helper, prepare_local_image};
pub use error::{BuildError, Result};
pub use layer_builder::LayerBuilder;
pub use output::{export_bundle, export_docker_archive, export_oci_layout};
pub use platform::Platform;
pub use reference::ImageRef;
pub use registry::push_images;
pub use store::{CachePrune, CacheUsage, Layer, LayerCompression, Store};
