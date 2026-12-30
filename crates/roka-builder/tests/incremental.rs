use std::fs::{self, File};
use std::time::UNIX_EPOCH;

use roka_builder::{BuildOptions, LayerCompression, Result, build};

#[tokio::test]
async fn multi_source_hits_and_reverts_skip_compression_and_verify_content() -> Result<()> {
    for (compression, copy) in [
        (LayerCompression::Zstd, "COPY --link assets/* /app/"),
        // WORKDIR materializes a tree even when the directory already exists.
        (
            LayerCompression::Gzip,
            "WORKDIR /\nCOPY --link --from=files a z /app/",
        ),
    ] {
        let dir = tempfile::tempdir()?;
        let context = dir.path().join("project");
        let assets = context.join("assets");
        fs::create_dir_all(&assets)?;
        fs::write(
            context.join("Dockerfile"),
            format!("FROM scratch\n{copy}\n"),
        )?;
        let mut opts = BuildOptions::new(&context);
        opts.store = Some(dir.path().join("store"));
        opts.compression = compression;
        opts.named_contexts.insert("files".into(), assets.clone());

        // COPY walks arguments in reverse order. Edit a after a long prefix
        // of unchanged data in z, keeping both size and timestamp identical.
        let tail = assets.join("a");
        fs::write(&tail, b"before")?;
        fs::write(assets.join("z"), vec![42; 512 * 1024])?;
        let modified = fs::metadata(&tail)?.modified()?;
        let original = build(opts.clone()).await?;
        let blobs = File::open(original.store.blobs_dir())?;
        // Starting a compressor creates a temporary file in the blob
        // directory, even if the output is discarded after a cache hit.
        blobs.set_modified(UNIX_EPOCH)?;
        assert_eq!(build(opts.clone()).await?.layers, original.layers);
        assert_eq!(blobs.metadata()?.modified()?, UNIX_EPOCH);

        fs::write(&tail, b"edited")?;
        File::open(&tail)?.set_modified(modified)?;
        let edited = build(opts.clone()).await?;
        assert_ne!(edited.config_id, original.config_id);
        let mut uncached = opts.clone();
        uncached.no_cache = true;
        assert_eq!(build(uncached).await?.layers, edited.layers);

        fs::write(&tail, b"before")?;
        File::open(&tail)?.set_modified(modified)?;
        blobs.set_modified(UNIX_EPOCH)?;
        assert_eq!(build(opts.clone()).await?.layers, original.layers);
        assert_eq!(blobs.metadata()?.modified()?, UNIX_EPOCH);

        // Prefix predictions never authorize using a damaged blob.
        let layer = &original.layers[0];
        fs::write(original.blob_path(&layer.digest), b"damaged")?;
        let repaired = build(opts).await?;
        assert_eq!(repaired.layers, original.layers);
        assert!(repaired.store.verify_blob(layer));
    }
    Ok(())
}
