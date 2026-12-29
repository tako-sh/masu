mod build;
mod container;

use clap::{Parser, Subcommand};
use masu_oci::client;
use std::process::ExitCode;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Parser)]
#[command(version, about = "Build and run rootless Linux containers")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Build an image from a Dockerfile
    Build(build::BuildArgs),
    /// Download an image into the local runtime
    Pull { image: String },
    /// Create and start a container
    Run(container::RunArgs),
    /// List running containers
    Ps {
        /// Include stopped containers
        #[arg(short, long)]
        all: bool,
    },
    /// Show the state of a container
    Inspect { container: String },
    /// Print the container's retained output
    Logs { container: String },
    /// Run a non-interactive command inside a running container
    Exec {
        container: String,
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Start a stopped container
    Start { container: String },
    /// Stop a container gracefully
    Stop {
        container: String,
        /// Seconds before forcing termination
        #[arg(short, long, default_value_t = 10)]
        time: u64,
    },
    /// Remove a stopped container
    Rm { container: String },
}

fn main() -> ExitCode {
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("__masu-builder-helper"))
    {
        masu_builder::helper_main();
    }
    let cli = Cli::parse();
    match tokio::runtime::Runtime::new()
        .map_err(Into::into)
        .and_then(|rt| rt.block_on(run(cli.command)))
    {
        Ok(code) => code,
        Err(error) => {
            eprintln!("masu: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn run(command: Command) -> Result<ExitCode> {
    use container::id;
    match command {
        Command::Build(args) => build::run(args).await?,
        Command::Pull { image } => println!("{}", container::pull(&image).await?),
        Command::Run(args) => return container::run(args).await,
        Command::Ps { all } => container::list(all).await?,
        Command::Inspect { container } => {
            let info = client::inspect(&id(&container).await?).await?;
            println!("{}", serde_json::to_string_pretty(&info)?);
        }
        Command::Logs { container } => {
            container::logs(&id(&container).await?, tokio::sync::watch::channel(true).1).await?
        }
        Command::Exec { container, command } => {
            let output = client::exec(&id(&container).await?, &command, vec![]).await?;
            print!("{}", output["stdout"].as_str().unwrap_or_default());
            eprint!("{}", output["stderr"].as_str().unwrap_or_default());
            return Ok(ExitCode::from(
                output["exit_code"]
                    .as_u64()
                    .and_then(|v| v.try_into().ok())
                    .unwrap_or(1),
            ));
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
    Ok(ExitCode::SUCCESS)
}
