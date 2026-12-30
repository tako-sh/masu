#![cfg(target_os = "linux")]

#[tokio::test]
#[ignore = "requires a running user supervisor and static /bin/busybox"]
async fn build_and_run_job() -> Result<(), Box<dyn std::error::Error>> {
    use roka_builder::{ImageBuilder, LayerBuilder};
    use roka_oci::{
        client::{ExitStatus, Instance},
        service::Service,
    };
    use tokio::io::AsyncReadExt;

    let socket = roka_oci::run_dir().join("control.sock");
    let runtime = Instance::connect(socket, roka_oci::data_dir()).await?;
    let cache = tempfile::tempdir()?;
    let image = ImageBuilder::new()
        .store(cache.path())
        .layer(
            LayerBuilder::new()
                .file("/bin/busybox", "/bin/busybox", 0o755)
                .data("/message", b"hello from Roka\n", 0o644),
        )
        .entrypoint(["/bin/busybox", "cat"])
        .cmd(["/message"])
        .build()
        .await?;
    let (layout, manifest) = image.runtime_layout()?;
    let image_id = runtime
        .import_layout(layout.path(), &manifest, &image.config_id)
        .await?;

    let name = format!("embedded-{}", std::process::id());
    let mut service = Service::new(&image_id, Some(&name));
    service.job = true;
    let id = runtime.run(service).await?;
    let status = runtime.wait_status(&id).await?;
    // A non-following stream takes its snapshot before returning.
    let output = runtime.log_stream(&id, false, false).await;
    runtime.remove_stopped(&id).await?;
    let mut message = String::new();
    output?.read_to_string(&mut message).await?;
    assert_eq!(status, ExitStatus::Code(0));
    assert_eq!(message, "hello from Roka\n");
    Ok(())
}
