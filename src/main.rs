mod archive;
mod cli;
mod compose;
mod domain;
#[cfg(target_os = "linux")]
mod image;
mod import;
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
#[cfg(target_os = "linux")]
mod storage;
mod terminal;

use clap::Parser;
#[cfg(target_os = "linux")]
use roka_oci::client;
use std::process::ExitCode;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn main() -> ExitCode {
    #[cfg(all(target_os = "linux", feature = "guest"))]
    roka_builder::enable_guest_helper(build::prepare_runtime);
    #[cfg(all(target_os = "linux", not(feature = "guest")))]
    roka_builder::enable_namespace_helper();
    #[cfg(any(target_os = "macos", all(target_os = "linux", feature = "guest")))]
    if let Some(result) = machine::internal() {
        return finish(result);
    }
    if let Some(result) = domain::internal() {
        return finish(result);
    }
    let cli = Cli::parse();
    finish(match cli.command {
        Command::Portless(args) => domain::run(args),
        Command::Import(args) => args
            .prepare()
            .and_then(|(command, _archive)| execute(command)),
        command => execute(command),
    })
}

fn execute(mut command: Command) -> Result<ExitCode> {
    if let Command::Compose(args) = &mut command
        && args.prepare()?
    {
        return Ok(ExitCode::SUCCESS);
    }
    if let Command::Exec {
        tty: true,
        size,
        interactive,
        ..
    } = &mut command
    {
        use std::io::IsTerminal;
        if *interactive && !std::io::stdin().is_terminal() {
            return Err("exec -it requires a terminal on stdin. Use -i for pipes".into());
        }
        *size = Some(terminal::dimensions());
    }
    #[cfg(target_os = "linux")]
    if matches!(command, Command::System(cli::SystemCommand::Install)) {
        install::install()?;
        return Ok(ExitCode::SUCCESS);
    }

    #[cfg(not(feature = "guest"))]
    let mdns = mdns_config(&mut command)?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(Into::into)
        .and_then(|rt| {
            rt.block_on(async move {
                #[cfg(not(feature = "guest"))]
                let session = match mdns {
                    Some((ip, names)) => Some(domain::start_mdns(ip, names).await?),
                    None => None,
                };
                let result = run(command).await;
                #[cfg(not(feature = "guest"))]
                if let Some(session) = session {
                    session.stop().await;
                    domain::ensure_if_active().await;
                }
                result
            })
        })
}

#[cfg(not(feature = "guest"))]
fn mdns_config(command: &mut Command) -> Result<Option<domain::MdnsConfig>> {
    match command {
        Command::Run(args) => {
            let Some(ip) = args.mdns else {
                return Ok(None);
            };
            if args.detach {
                return Err("--mdns requires attached mode".into());
            }
            if args.name.is_none() {
                args.name = Some(generated_name()?);
            }
            let name = args.name.clone().ok_or("missing container name")?;
            Ok(Some((ip, vec![(name.clone(), name)])))
        }
        Command::Compose(args) => args.mdns_session(),
        _ => Ok(None),
    }
}

#[cfg(not(feature = "guest"))]
fn generated_name() -> Result<String> {
    use std::fmt::Write as _;
    use std::io::Read;
    let mut bytes = [0u8; 6];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    let mut name = String::from("roka-");
    for byte in bytes {
        write!(&mut name, "{byte:02x}").unwrap();
    }
    Ok(name)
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
    if let Some((interactive, tty)) = command.session()
        && let Command::Exec {
            container,
            command,
            size,
            ..
        } = command
    {
        let socket = client::exec_stream(container, command, size).await?;
        return Ok(terminal::run(socket, interactive, tty).await?.into());
    }
    if let Command::Run(args) = &mut command {
        args.resolve_env()?;
    }
    use tokio::{
        io,
        signal::unix::{SignalKind, signal},
    };
    // Register before sending Launch. A signal received while the daemon
    // starts the task must stay queued until we know which ID to stop.
    let interrupt = (matches!(&command, Command::Run(args) if !args.detach)
        || matches!(&command, Command::Compose(args) if args.foreground())
        || matches!(&command, Command::Events { .. }))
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
        Command::System(cli::SystemCommand::Df { json }) => {
            stdout
                .write_all(storage::df(json).await?.as_bytes())
                .await?;
        }
        Command::System(cli::SystemCommand::Prune {
            apply,
            builder,
            keep,
        }) => {
            stdout
                .write_all(storage::prune(apply, keep, builder).await?.as_bytes())
                .await?;
        }
        Command::Doctor => {
            let (report, ready) = doctor::check().await;
            stdout.write_all(report.as_bytes()).await?;
            return Ok(u8::from(!ready));
        }
        Command::Compose(args) => return compose::run(*args, stdout, stderr, interrupt).await,
        Command::Build(args) => build::run(args).await?,
        Command::Pull { image, platform } => {
            stdout
                .write_all(
                    format!("{}\n", container::pull(&image, platform.as_deref()).await?).as_bytes(),
                )
                .await?
        }
        Command::Images { json } => {
            stdout
                .write_all(image::list(json).await?.as_bytes())
                .await?;
        }
        Command::Image(cmd) => {
            stdout
                .write_all(image::manage(cmd).await?.as_bytes())
                .await?
        }
        Command::Tag { source, target } => {
            client::image_tag(&image::source(&source)?, &image::tag(&target)?).await?;
        }
        Command::Push { image, destination } => {
            let digest = image::push(&image, destination.as_deref()).await?;
            stdout.write_all(format!("{digest}\n").as_bytes()).await?;
        }
        Command::Save { image, output } => {
            let reference = image::source(&image)?;
            if let Some(output) = output {
                let mut file = archive::Output::new(output)?;
                client::save_image(&reference, &mut file.writer).await?;
                file.commit().await?;
            } else {
                client::save_image(&reference, &mut stdout).await?;
            }
        }
        Command::Portless(_) => return Err("portless requires a local invocation".into()),
        Command::Import(_) => return Err("import requires a local invocation".into()),
        Command::Load { input, tag } => {
            let tag = tag.as_deref().map(image::tag).transpose()?;
            let id = client::load_archive(&input).await?;
            if let Some(tag) = tag {
                client::image_tag(&id, &tag).await?;
            }
            stdout.write_all(format!("{id}\n").as_bytes()).await?;
        }
        Command::Volume(cmd) => {
            let prefix = format!("{}_", container::VOLUME_PROJECT);
            match cmd {
                cli::VolumeCommand::Ls { json } => {
                    let all = client::volumes().await?;
                    let names: Vec<_> =
                        all.iter().filter_map(|n| n.strip_prefix(&prefix)).collect();
                    if json {
                        stdout
                            .write_all(format!("{}\n", serde_json::to_string(&names)?).as_bytes())
                            .await?;
                    } else {
                        for name in names {
                            stdout.write_all(format!("{name}\n").as_bytes()).await?;
                        }
                    }
                }
                cli::VolumeCommand::Backup { name, output } => {
                    let volume = format!("{prefix}{name}");
                    if let Some(output) = output {
                        let mut file = archive::Output::new(output)?;
                        client::backup_volume(&volume, &mut file.writer).await?;
                        file.commit().await?;
                    } else {
                        client::backup_volume(&volume, &mut stdout).await?;
                    }
                }
                cli::VolumeCommand::Restore { name, input } => {
                    client::restore_volume(&format!("{prefix}{name}"), &input).await?;
                }
                cli::VolumeCommand::Rm { name } => {
                    client::remove_volume(&format!("{prefix}{name}")).await?
                }
            }
        }
        Command::Run(args) => return container::run(args, stdout, stderr, interrupt).await,
        Command::Ps { all, json } => {
            stdout
                .write_all(container::list(all, json).await?.as_bytes())
                .await?
        }
        Command::Health { container } => {
            let health = client::health(&id(&container).await?).await?;
            stdout
                .write_all(format!("{}\n", serde_json::to_string(&health)?).as_bytes())
                .await?;
        }
        Command::Stats { containers } => {
            let mut ids = Vec::new();
            if containers.is_empty() {
                ids.extend(client::ps(false).await?.into_iter().map(|task| task.id));
            } else {
                for name in containers {
                    ids.push(id(&name).await?);
                }
            }
            let stats = client::stats(&ids).await?;
            stdout
                .write_all(format!("{}\n", serde_json::to_string(&stats)?).as_bytes())
                .await?;
        }
        Command::Events { container } => {
            let mut events = client::watch(&id(&container).await?).await?;
            let mut event = roka_oci::observe::Event {
                kind: roka_oci::observe::EventKind::Snapshot,
                status: events.current().clone(),
            };
            tokio::pin!(interrupt);
            loop {
                stdout
                    .write_all(format!("{}\n", serde_json::to_string(&event)?).as_bytes())
                    .await?;
                stdout.flush().await?;
                tokio::select! {
                    next = events.next_event() => match next? {
                        Some(next) => event = next,
                        None => break,
                    },
                    signal = &mut interrupt => {
                        signal?;
                        break;
                    }
                }
            }
        }
        Command::Inspect { container } => {
            let info = client::inspect(&id(&container).await?).await?;
            stdout
                .write_all(format!("{}\n", serde_json::to_string_pretty(&info)?).as_bytes())
                .await?;
        }
        Command::Logs {
            container,
            follow,
            tail,
            since,
            timestamps,
        } => {
            let options = client::LogOptions {
                tail,
                since,
                timestamps,
            };
            let id = id(&container).await?;
            let (done, finished) = tokio::sync::watch::channel(!follow);
            let wait = async {
                if follow {
                    client::wait(&id).await?;
                    done.send_replace(true);
                }
                Ok::<_, String>(())
            };
            tokio::try_join!(
                wait,
                client::copy_logs(&id, false, &mut stdout, finished.clone(), options),
                client::copy_logs(&id, true, &mut stderr, finished, options),
            )?;
        }
        Command::Exec {
            container, command, ..
        } => {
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
        Command::Start { container } => {
            client::start(&id(&container).await?).await?;
            #[cfg(not(feature = "guest"))]
            domain::ensure_if_active().await;
        }
        Command::Stop { container, time } => client::stop(&id(&container).await?, time).await?,
        Command::Rm { container } => client::remove_stopped(&id(&container).await?).await?,
    }
    stdout.flush().await?;
    Ok(0)
}

#[cfg(target_os = "macos")]
async fn run(command: Command) -> Result<ExitCode> {
    match command {
        Command::Compose(args) => compose::macos::run(args).await,
        other => machine::host::run(other).await,
    }
}
