mod cli;
use cli::{Cli, Command};
#[cfg(target_os = "linux")]
mod build;
#[cfg(target_os = "linux")]
mod container;
#[cfg(target_os = "linux")]
mod doctor;
#[cfg(target_os = "linux")]
mod install;
#[cfg(any(target_os = "macos", feature = "guest", test))]
mod machine;

use clap::Parser;
#[cfg(target_os = "linux")]
use roka_oci::client;
use std::process::ExitCode;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn main() -> ExitCode {
    #[cfg(target_os = "linux")]
    roka_builder::enable_namespace_helper();
    #[cfg(any(target_os = "macos", all(target_os = "linux", feature = "guest")))]
    if let Some(result) = machine::internal() {
        return finish(result);
    }
    let cli = Cli::parse();
    finish(execute(cli.command))
}

fn execute(command: Command) -> Result<ExitCode> {
    #[cfg(target_os = "linux")]
    if matches!(command, Command::System(cli::SystemCommand::Install)) {
        install::install()?;
        return Ok(ExitCode::SUCCESS);
    }
    #[cfg(target_os = "macos")]
    use machine::host::run;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(Into::into)
        .and_then(|rt| rt.block_on(run(command)))
}

fn finish(result: Result<ExitCode>) -> ExitCode {
    match result {
        Ok(code) => code,
        Err(error) => {
            eprintln!("roka: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(target_os = "linux")]
async fn run(mut command: Command) -> Result<ExitCode> {
    if let Command::Run(args) = &mut command {
        args.resolve_env()?;
    }
    use tokio::{
        io,
        signal::unix::{SignalKind, signal},
    };
    // Register before sending Launch. A signal received while the daemon
    // starts the task must stay queued until we know which ID to stop.
    let interrupt = matches!(&command, Command::Run(args) if !args.detach)
        .then(|| signal(SignalKind::interrupt()))
        .transpose()?;
    let status = dispatch(command, io::stdout(), io::stderr(), async move {
        let Some(mut signal) = interrupt else {
            return std::future::pending().await;
        };
        signal.recv().await;
        Ok(())
    })
    .await?;
    Ok(status.into())
}

// The guest bridge supplies per-request output streams and cancellation.
// Normal Linux invocations use the exact same command handlers.
#[cfg(target_os = "linux")]
async fn dispatch(
    command: Command,
    mut stdout: impl tokio::io::AsyncWrite + Unpin,
    mut stderr: impl tokio::io::AsyncWrite + Unpin,
    interrupt: impl Future<Output = std::io::Result<()>>,
) -> Result<u8> {
    use container::id;
    use tokio::io::AsyncWriteExt;
    match command {
        Command::System(cli::SystemCommand::Install) => {
            return Err("installation requires a local Linux invocation".into());
        }
        Command::Doctor => {
            let (report, ready) = doctor::check().await;
            stdout.write_all(report.as_bytes()).await?;
            return Ok(u8::from(!ready));
        }
        Command::Build(args) => build::run(args).await?,
        Command::Pull { image } => {
            stdout
                .write_all(format!("{}\n", container::pull(&image).await?).as_bytes())
                .await?
        }
        Command::Image(cli::ImageCommand::Prune { apply, keep }) => {
            use std::fmt::Write;
            let images = client::prune_images(&keep, apply).await?;
            let mut report = String::new();
            let mut total = 0u128;
            for image in &images {
                total += u128::from(image.allocated_bytes);
                writeln!(report, "{}  {} bytes", image.id, image.allocated_bytes)?;
            }
            let action = if apply {
                "Removed"
            } else {
                "Dry run. Would remove"
            };
            let count = images.len();
            let suffix = if count == 1 { "" } else { "s" };
            writeln!(
                report,
                "{action} {count} runtime image{suffix} ({total} allocated bytes)."
            )?;
            if !apply && !images.is_empty() {
                report.push_str(
                    "Use --keep IMAGE for each external deployment and --apply to delete.\n",
                );
            }
            stdout.write_all(report.as_bytes()).await?;
        }
        Command::Run(args) => return container::run(args, stdout, stderr, interrupt).await,
        Command::Ps { all, json } => {
            stdout
                .write_all(container::list(all, json).await?.as_bytes())
                .await?
        }
        Command::Inspect { container } => {
            let info = client::inspect(&id(&container).await?).await?;
            stdout
                .write_all(format!("{}\n", serde_json::to_string_pretty(&info)?).as_bytes())
                .await?;
        }
        Command::Logs { container } => {
            container::logs(
                &id(&container).await?,
                tokio::sync::watch::channel(true).1,
                &mut stdout,
                &mut stderr,
            )
            .await?
        }
        Command::Exec { container, command } => {
            let output = client::exec_container(container, command).await?;
            stdout
                .write_all(output["stdout"].as_str().unwrap_or_default().as_bytes())
                .await?;
            stdout.flush().await?;
            stderr
                .write_all(output["stderr"].as_str().unwrap_or_default().as_bytes())
                .await?;
            stderr.flush().await?;
            return Ok(output["exit_code"]
                .as_u64()
                .and_then(|v| v.try_into().ok())
                .unwrap_or(1));
        }
        Command::Start { container } => client::start(&id(&container).await?).await?,
        Command::Stop { container, time } => client::stop(&id(&container).await?, time).await?,
        Command::Rm { container } => client::remove_stopped(&id(&container).await?).await?,
    }
    stdout.flush().await?;
    Ok(0)
}
