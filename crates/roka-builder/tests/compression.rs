use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::MetadataExt;

use flate2::read::GzDecoder;
use roka_builder::{BuildOptions, LayerCompression, NamedBaseImage, build};
use serde_json::Value;
use sha2::{Digest, Sha256};

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn helper_requests_preserve_old_defaults_and_new_options() -> TestResult {
    let mut request = serde_json::to_value(BuildOptions::new("."))?;
    assert_eq!(request["compression"], "zstd");
    request.as_object_mut().unwrap().remove("compression");
    request.as_object_mut().unwrap().remove("remote_only");
    let mut opts: BuildOptions = serde_json::from_value(request)?;
    assert_eq!(opts.compression, LayerCompression::Zstd);
    assert!(!opts.remote_only);
    opts.compression = LayerCompression::Gzip;
    opts.remote_only = true;
    let request = serde_json::to_value(opts)?;
    assert_eq!(request["compression"], "gzip");
    let opts: BuildOptions = serde_json::from_value(request)?;
    assert_eq!(opts.compression, LayerCompression::Gzip);
    assert!(opts.remote_only);
    Ok(())
}

#[tokio::test]
async fn switching_compression_preserves_diff_ids_and_both_caches() -> TestResult {
    let dir = tempfile::tempdir()?;
    let context = dir.path().join("src");
    fs::create_dir_all(context.join("inputs"))?;
    // Above the COPY cache threshold for both staged and streaming layers.
    fs::write(context.join("inputs/data"), vec![42; 160 * 1024])?;
    fs::write(
        context.join("Dockerfile"),
        "FROM scratch AS source\n\
         COPY inputs/ /inputs/\n\
         FROM source\n\
         WORKDIR /work\n\
         COPY --link inputs/ /linked/\n\
         ADD inputs/data /added\n\
         COPY --from=source /inputs/data ./data\n",
    )?;
    let mut opts = BuildOptions::new(&context);
    opts.store = Some(dir.path().join("store"));
    let zstd = build(opts.clone()).await?;
    opts.compression = LayerCompression::Gzip;
    let gzip = build(opts.clone()).await?;
    assert_eq!(zstd.config_id, gzip.config_id);
    assert_eq!(gzip.layers.len(), 5);
    for (original, compressed) in zstd.layers.iter().zip(&gzip.layers) {
        assert!(original.is_zstd());
        assert_eq!(
            compressed.media_type,
            "application/vnd.oci.image.layer.v1.tar+gzip"
        );
        assert_eq!(original.diff_id, compressed.diff_id);
        assert_ne!(original.digest, compressed.digest);
        assert!(gzip.store.verify_blob(compressed));
        let mut decoder = GzDecoder::new(gzip.store.open_blob(&compressed.digest)?);
        assert_eq!(decoder.header().unwrap().mtime(), 0);
        let mut tar = Vec::new();
        decoder.read_to_end(&mut tar)?;
        assert_eq!(
            compressed.diff_id,
            format!("sha256:{}", hex::encode(Sha256::digest(&tar)))
        );
        assert_eq!(
            tar,
            zstd::decode_all(zstd.store.open_blob(&original.digest)?)?
        );
    }

    // Re-encoding would atomically replace the blob even when bytes match.
    for (compression, original) in [
        (LayerCompression::Zstd, &zstd),
        (LayerCompression::Gzip, &gzip),
    ] {
        opts.compression = compression;
        let blobs = original
            .layers
            .iter()
            .map(|layer| original.store.open_blob(&layer.digest))
            .collect::<Result<Vec<File>, _>>()?;
        let repeated = build(opts.clone()).await?;
        assert_eq!(original.layers, repeated.layers);
        for (layer, old) in repeated.layers.iter().zip(blobs) {
            assert_eq!(
                old.metadata()?.ino(),
                fs::metadata(repeated.blob_path(&layer.digest))?.ino()
            );
        }
    }
    opts.compression = LayerCompression::Gzip;
    opts.no_cache = true;
    assert_eq!(gzip.layers, build(opts).await?.layers);
    Ok(())
}

#[tokio::test]
async fn gzip_keeps_inherited_layers_intact_in_the_oci_manifest() -> TestResult {
    let dir = tempfile::tempdir()?;
    let context = dir.path().join("src");
    fs::create_dir(&context)?;
    let recipe = context.join("Dockerfile");
    fs::write(&recipe, "FROM scratch\nCOPY data /base\n")?;
    fs::write(context.join("data"), b"base")?;
    let mut opts = BuildOptions::new(&context);
    opts.store = Some(dir.path().join("store"));
    let base = build(opts.clone()).await?;
    opts.named_contexts.insert("base".into(), context.clone());
    opts.named_context_bases.insert(
        "base".into(),
        NamedBaseImage {
            config: base.config.clone(),
            layers: base.layers.clone(),
        },
    );
    opts.compression = LayerCompression::Gzip;
    fs::write(&recipe, "FROM base\nCOPY data /new\n")?;
    fs::write(context.join("data"), b"new")?;
    let image = build(opts).await?;
    assert_eq!(image.layers[0], base.layers[0]);
    let (layout, digest) = image.runtime_layout()?;
    let manifest: Value = serde_json::from_slice(&fs::read(
        layout
            .path()
            .join("blobs/sha256")
            .join(digest.strip_prefix("sha256:").unwrap()),
    )?)?;
    assert_eq!(
        manifest["layers"][0]["mediaType"],
        "application/vnd.oci.image.layer.v1.tar+zstd"
    );
    assert_eq!(
        manifest["layers"][1]["mediaType"],
        "application/vnd.oci.image.layer.v1.tar+gzip"
    );
    let root = dir.path().join("rootfs");
    image.materialize_rootfs(&root)?;
    assert_eq!(fs::read(root.join("base"))?, b"base");
    assert_eq!(fs::read(root.join("new"))?, b"new");
    Ok(())
}
