use crate::Result;
use crate::cli::RunArgs;
use roka_builder::ImageRef;
use roka_oci::{
    client,
    service::{Mount, Network, PublishedPort, Service},
};
use std::{fmt::Write, io::Read};
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::watch;

pub(crate) fn is_id(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b,b'0'..=b'9'|b'a'..=b'f'))
}

pub async fn pull(image: &str, platform: Option<&str>) -> Result<String> {
    let reference = ImageRef::parse(image)?.canonical_name();
    let id = client::pull(&reference, platform).await?;
    client::image_tag(&id, &client::local_tag(&reference)).await?;
    Ok(id)
}

async fn launch(
    mut service: Service,
    image: &str,
    platform: Option<&str>,
    auto_remove: bool,
    interrupt: impl Future<Output = std::io::Result<()>>,
) -> Result<Option<String>> {
    use client::LaunchResult;
    let raw = image.strip_prefix("sha256:").unwrap_or(image);
    if let Some(platform) = platform {
        // Tags can name an image from a previous build for another platform.
        // Pin the inspected ID to prevent a concurrent retag changing the launch.
        let arch = roka_oci::images::runtime_architecture(Some(platform))?;
        let alias = crate::image::source(image)?;
        let local = match client::inspect_image(&alias).await {
            Ok(info) if info["Architecture"] == arch => Some(format!(
                "sha256:{}",
                info["Id"]
                    .as_str()
                    .filter(|id| is_id(id))
                    .ok_or("invalid image ID")?
            )),
            Ok(_) if is_id(raw) => return Err(format!("image ID does not match {platform}").into()),
            Ok(_) => None,
            Err(e) if e == "image not found" && !is_id(raw) => None,
            Err(e) => return Err(e.into()),
        };
        service.image = match local {
            Some(id) => id,
            None => tokio::select! {
                biased;
                signal = interrupt => { signal?; return Ok(None); }
                id = pull(image, Some(platform)) => id?,
            },
        };
    } else if is_id(raw) {
        service.image = format!("sha256:{raw}");
    } else {
        let reference = ImageRef::parse(image)?.canonical_name();
        // Only an absent alias before reservation permits a second request.
        service.image = client::local_tag(&reference);
        match client::launch(service.clone(), auto_remove).await? {
            LaunchResult::Started(id) => return Ok(Some(id)),
            // At this point no task has been reserved. We can abandon a pull
            // on Ctrl+C, but must always await an in-flight Launch reply.
            LaunchResult::MissingTag => {
                service.image = tokio::select! {
                    biased;
                    signal = interrupt => {
                        signal?;
                        return Ok(None);
                    }
                    digest = pull(&reference, None) => digest?,
                }
            }
        }
    }
    match client::launch(service, auto_remove).await? {
        LaunchResult::Started(id) => Ok(Some(id)),
        LaunchResult::MissingTag => Err("unexpected tag miss for a pinned image".into()),
    }
}

fn default_name() -> Result<String> {
    let mut bytes = [0; 6];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(format!("roka-{}", hex::encode(bytes)))
}

pub(crate) const VOLUME_PROJECT: &str = "local";

fn mount(value: &str) -> Result<Mount> {
    let mut parts = value.split(':');
    let source = parts.next().unwrap();
    let target = parts.next().ok_or("expected SOURCE:/TARGET[:ro|rw]")?;
    if source.is_empty() || !target.starts_with('/') {
        return Err("expected SOURCE:/TARGET[:ro|rw]".into());
    }
    let read_only = match (parts.next(), parts.next()) {
        (Some("ro"), None) => true,
        (None | Some("rw"), None) => false,
        _ => return Err("expected mount mode ro or rw".into()),
    };
    if source.starts_with('/') {
        return Ok(Mount::bind(source, target, read_only)?);
    }
    if source.contains('/') {
        return Err("bind sources must be absolute paths".into());
    }
    Ok(Mount::Volume {
        source: format!("{VOLUME_PROJECT}_{source}"),
        target: target.into(),
        read_only,
        nocopy: false,
    })
}

pub async fn run(
    args: RunArgs,
    mut stdout: impl AsyncWrite + Unpin,
    stderr: impl AsyncWrite + Unpin,
    interrupt: impl Future<Output = std::io::Result<()>>,
) -> Result<u8> {
    let name = match args.name {
        Some(name) => name,
        None => default_name()?,
    };
    let mut service = Service::new(&args.image, Some(&name));
    #[cfg(not(feature = "guest"))]
    let published = args
        .publish
        .iter()
        .any(|publication| publication.2.is_tcp());
    for crate::cli::Publication(host, target, protocol) in args.publish {
        let ports = if protocol.is_tcp() {
            &mut service.ports
        } else {
            &mut service.udp_ports
        };
        ports.push(PublishedPort {
            host: Some(host),
            target,
        });
    }
    if let Some(hostname) = args.hostname {
        service.set_hostname(hostname)?;
    }
    service.user = args.user;
    service.read_only = args.read_only;
    service.limits.cpus = args.cpus;
    service.limits.memory = args.memory;
    service.limits.swap = args.memory_swap;
    service.program.command = args.command;
    service.program.entrypoint = args
        .entrypoint
        .map(|value| (!value.is_empty()).then_some(value).into_iter().collect());
    service.limits.pids = args.pids_limit;
    service.workdir = args.workdir;
    service.job = args.job;
    service.restart = args.restart;
    if let Some(network) = args.network {
        let mut network = Network::named(network);
        network.aliases.push(name);
        for alias in args.network_alias {
            if !network.aliases.contains(&alias) {
                network.aliases.push(alias);
            }
        }
        service.networks.push(network);
    }
    for source in args.volume {
        let mount = mount(&source)?;
        if matches!(&mount, Mount::Volume { .. }) {
            service.volume_project = Some(VOLUME_PROJECT.into());
        }
        service.mounts.push(mount);
    }
    let mut seen = std::collections::HashSet::new();
    for entry in args.env.iter().rev() {
        let (key, value) = entry.split_once('=').ok_or("expected KEY=VALUE")?;
        if seen.insert(key) {
            service.env.push((key.to_owned(), value.to_owned()));
        }
    }
    service.env.reverse();
    for label in args.labels {
        let (key, value) = label.split_once('=').ok_or("--label expects KEY=VALUE")?;
        if key.starts_with("sh.roka.") || key.starts_with("com.docker.compose.") {
            return Err("reserved runtime label".into());
        }
        service.labels.push((key.into(), value.into()));
    }
    service
        .labels
        .push(("sh.roka.image".into(), args.image.clone()));
    tokio::pin!(interrupt);
    let Some(id) = launch(
        service,
        &args.image,
        args.platform.as_deref(),
        args.rm,
        &mut interrupt,
    )
    .await?
    else {
        return Ok(130);
    };
    #[cfg(not(feature = "guest"))]
    if published {
        let _ = crate::domain::ensure_auto();
    }
    if args.detach {
        stdout.write_all(format!("{id}\n").as_bytes()).await?;
        stdout.flush().await?;
        return Ok(0);
    }
    let (done, finished) = watch::channel(false);
    let wait = async {
        let exit = tokio::select! {
            biased;
            signal=interrupt=>async {
                signal.map_err(|e|e.to_string())?;
                client::stop(&id,10).await?;
                client::wait(&id).await
            }.await,
            status=client::wait(&id)=>status,
        };
        done.send_replace(true);
        exit
    };
    let (exit, printed) = tokio::join!(wait, logs(&id, finished, stdout, stderr));
    let exit = exit?;
    if args.rm {
        client::remove_stopped(&id).await?;
    }
    printed?;
    u8::try_from(exit)
        .map_err(|_| format!("container {id} exited, but its outcome is unknown").into())
}

async fn logs(
    id: &str,
    finished: watch::Receiver<bool>,
    stdout: impl AsyncWrite + Unpin,
    mut stderr: impl AsyncWrite + Unpin,
) -> Result<()> {
    let (out, err) = tokio::try_join!(
        client::copy_run_output(id, false, stdout, finished.clone()),
        client::copy_run_output(id, true, &mut stderr, finished)
    )?;
    // Keep diagnostics out of stdout and preserve the program's exit status
    // even if stderr closes before the warning can be delivered.
    for (stream, skipped) in [("stdout", out), ("stderr", err)] {
        if skipped > 0 {
            let unit = if skipped == 1 { "byte" } else { "bytes" };
            let warning = format!(
                "warning: roka run skipped {skipped} {unit} of {stream} because the log buffer wrapped\n"
            );
            let _ = stderr.write_all(warning.as_bytes()).await;
            let _ = stderr.flush().await;
        }
    }
    Ok(())
}

pub async fn id(key: &str) -> Result<String> {
    Ok(client::resolve_task(key).await?)
}

pub async fn list(all: bool, json: bool) -> Result<String> {
    let mut output = String::new();
    let mut tasks = client::ps(all).await?;
    tasks.sort_by(|a, b| a.name.cmp(&b.name));
    if json {
        return Ok(format!("{}\n", serde_json::to_string(&tasks)?));
    }
    writeln!(
        output,
        "{:<12}  {:<20}  {:<12}  {:<24}  PORTS",
        "ID", "NAME", "STATE", "IMAGE"
    )?;
    for task in tasks {
        let ports = task
            .ports
            .into_iter()
            .map(|(host, target)| format!("{host}->{target}"))
            .chain(
                task.udp_ports
                    .into_iter()
                    .map(|(host, target)| format!("{host}->{target}/udp")),
            )
            .collect::<Vec<_>>()
            .join(", ");
        writeln!(
            output,
            "{:<12.12}  {:<20}  {:<12}  {:<24}  {}",
            task.id, task.name, task.state, task.image, ports
        )?;
    }
    Ok(output)
}
