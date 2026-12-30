//! Rootless OCI controller and its transient namespace and job entry points.
#[cfg(target_os = "linux")]
use roka_oci::supervision;
#[cfg(not(target_os = "linux"))]
fn main() {
    panic!("roka-runtime requires Linux");
}

#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mode = std::env::args()
        .nth(1)
        .ok_or("expected a runtime command")?;
    let args = std::env::args().skip(2).collect::<Vec<_>>();
    // Enter the owner namespaces before starting any runtime threads.
    match mode.as_str() {
        // Keep the owner namespaces alive across supervisor upgrades without
        // loading another utility, starting an executor or installing handlers.
        "runtime-anchor" => loop {
            rustix::event::pause();
        },
        "runtime-record" => {
            return roka_oci::task::record(&args).map_err(|e| std::io::Error::other(e).into());
        }
        "runtime-exec" => {
            return roka_oci::namespaces::exec_in_owner(&args)
                .map_err(|e| std::io::Error::other(e).into());
        }
        "runtime-enter" => roka_oci::namespaces::enter_runtime().map_err(std::io::Error::other)?,
        _ => {}
    }
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .init();
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    executor
        .block_on(async {
            if matches!(
                mode.as_str(),
                "runtime" | "runtime-enter" | "runtime-network"
            ) {
                supervision::watchdog();
            }
            match mode.as_str() {
                "runtime-network" => roka_oci::network::serve_owner(&roka_oci::run_dir()).await,
                "runtime" | "runtime-enter" => roka_oci::serve().await,
                "runtime-ctl" => roka_oci::control::run(&args).await,
                _ => Err(format!("unknown runtime command: {mode}")),
            }
        })
        .map_err(std::io::Error::other)?;
    Ok(())
}
