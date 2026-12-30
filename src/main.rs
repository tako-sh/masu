mod cli;
use cli::{Cli, Command};
#[cfg(target_os = "linux")]
mod build;
#[cfg(target_os = "linux")]
mod container;
#[cfg(any(target_os = "macos", feature = "guest", test))]
mod machine;

use clap::Parser;
#[cfg(target_os = "linux")]
use masu_oci::client;
use std::process::ExitCode;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn main() -> ExitCode {
    #[cfg(any(target_os = "macos", all(target_os = "linux", feature = "guest")))]
    if let Some(result) = machine::internal() {
        return finish(result);
    }
    #[cfg(target_os = "linux")]
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("__masu-builder-helper"))
    {
        masu_builder::helper_main();
    }
    let cli = Cli::parse();
    finish(execute(cli.command))
}

fn execute(command: Command) -> Result<ExitCode> {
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
            eprintln!("masu: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(target_os = "linux")]
async fn run(command: Command) -> Result<ExitCode> {
    use tokio::io;
    let status = dispatch(command, io::stdout(), io::stderr(), tokio::signal::ctrl_c()).await?;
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
        Command::Build(args) => build::run(args).await?,
        Command::Pull { image } => {
            stdout
                .write_all(format!("{}\n", container::pull(&image).await?).as_bytes())
                .await?
        }
        Command::Run(args) => return container::run(args, stdout, stderr, interrupt).await,
        Command::Ps { all } => {
            stdout
                .write_all(container::list(all).await?.as_bytes())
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
            let output = client::exec(&id(&container).await?, &command, vec![]).await?;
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
        Command::Rm { container } => {
            let id = id(&container).await?;
            let info = client::inspect(&id).await?;
            if !matches!(info["state"].as_str(), Some("exited" | "created")) {
                return Err("stop the container before removing it".into());
            }
            client::remove(&id).await?;
        }
    }
    stdout.flush().await?;
    Ok(0)
}
