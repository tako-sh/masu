use std::fs;
use std::os::unix::fs::PermissionsExt;

use roka_builder::{
    ImageBuilder, LayerBuilder, LayerCompression, Platform, Result, export_oci_layout,
};
use serde_json::json;

#[tokio::test]
async fn layer_order_config_and_files_survive_export() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let dir = temp.path();
    fs::create_dir(dir.join("static"))?;
    fs::write(dir.join("static/index"), "original")?;
    fs::write(dir.join("service"), b"executable")?;
    let builder = ImageBuilder::new()
        .store(dir.join("store"))
        .platform(Platform::parse("linux/arm64")?)
        .layer(
            LayerBuilder::new()
                .file(dir.join("service"), "/bin/service", 0o755)
                .directory(dir.join("static"), "/www"),
        )
        .layer(LayerBuilder::new().data("/www/index", [0, 1, 255], 0o640))
        .env("PATH", "/bin")
        .label("version", "v1")
        .cmd(["--root", "/www"])
        .entrypoint(["/bin/service"]);

    let image = builder.clone().build().await?;
    assert_eq!(image.layers.len(), 2);
    assert!(image.layers.iter().all(|layer| layer.is_zstd()));
    assert_eq!(image.config["architecture"], "arm64");
    assert_eq!(image.config["history"].as_array().unwrap().len(), 2);
    let config = &image.config["config"];
    assert_eq!(config["Entrypoint"], json!(["/bin/service"]));
    assert_eq!(config["Cmd"], json!(["--root", "/www"]));
    assert_eq!(config["Env"], json!(["PATH=/bin"]));
    assert_eq!(config["Labels"]["version"], "v1");

    let gzip = builder.compression(LayerCompression::Gzip).build().await?;
    assert_eq!(image.config_id, gzip.config_id);
    let layout = dir.join("layout");
    export_oci_layout(&gzip, &layout, "service:v1")?;
    for layer in &gzip.layers {
        assert!(layer.media_type.ends_with("+gzip"));
        let path = layout.join("blobs/sha256").join(layer.digest_hex()?);
        assert_eq!(fs::read(path)?, fs::read(gzip.blob_path(&layer.digest))?);
    }
    let root = dir.join("rootfs");
    gzip.materialize_rootfs(&root)?;
    for (name, bytes, mode) in [
        ("bin/service", b"executable".as_slice(), 0o755),
        ("www/index", &[0, 1, 255], 0o640),
    ] {
        let path = root.join(name);
        assert_eq!(fs::read(&path)?, bytes);
        assert_eq!(fs::metadata(path)?.permissions().mode() & 0o777, mode);
    }
    Ok(())
}

#[tokio::test]
async fn invalid_runtime_config_is_rejected_before_building() {
    for image in [
        ImageBuilder::new().env("BAD=NAME", "value"),
        ImageBuilder::new().env("KEY", "a\0b"),
        ImageBuilder::new().entrypoint(["/bin\0/app"]),
        ImageBuilder::new().cmd(["--arg=\0"]),
    ] {
        let error = image.build().await.unwrap_err();
        assert!(error.to_string().contains("environment"));
    }
}

#[tokio::test]
async fn local_builds_reject_remote_only_and_identify_the_failing_layer() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let builder = ImageBuilder::new().store(dir.path());
    let error = builder.clone().remote_only(true).build().await.unwrap_err();
    assert!(error.to_string().contains("remote-only"));
    let error = builder
        .layer(LayerBuilder::new().data("/a", b"a", 0o644))
        .layer(LayerBuilder::new().data("../b", b"b", 0o644))
        .build()
        .await
        .unwrap_err();
    assert!(error.to_string().contains("layer 2"));
    Ok(())
}
