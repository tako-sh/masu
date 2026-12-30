//! Build a scratch image and run it through an explicitly selected supervisor.
#[cfg(target_os = "linux")]
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    use roka_builder::{ImageBuilder, LayerBuilder};
    use roka_oci::{
        client::{ExitStatus, Instance},
        service::Service,
    };
    use tokio::io::AsyncReadExt;

    let [socket, data, store, busybox]: [_; 4] = std::env::args_os()
        .skip(1)
        .collect::<Vec<_>>()
        .try_into()
        .map_err(|_| "expected SOCKET DATA_DIRECTORY BUILD_CACHE STATIC_BUSYBOX")?;
    let runtime = Instance::connect(socket, data).await?;
    let image = ImageBuilder::new()
        .store(store)
        .layer(
            LayerBuilder::new()
                .file(busybox, "/bin/busybox", 0o755)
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
    if status != ExitStatus::Code(0) || message != "hello from Roka\n" {
        return Err(format!("unexpected task result (status {status:?})").into());
    }
    print!("{message}");
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("This example requires a local Linux supervisor.");
}
