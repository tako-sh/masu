use crate::Result;
use crate::cli::RunArgs;
use roka_builder::ImageRef;
use roka_oci::{
    client,
    service::{PublishedPort, Service},
};
use std::{fmt::Write, io::Read};
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::watch;

fn is_id(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b,b'0'..=b'9'|b'a'..=b'f'))
}

pub async fn pull(image: &str) -> Result<String> {
    let reference = ImageRef::parse(image)?.canonical_name();
    let id = client::pull(&reference, None).await?;
    client::image_tag(&id, &client::local_tag(&reference)).await?;
    Ok(id)
}

async fn launch(
    mut service: Service,
    image: &str,
    auto_remove: bool,
    interrupt: impl Future<Output = std::io::Result<()>>,
) -> Result<Option<String>> {
    use client::LaunchResult;
    let raw = image.strip_prefix("sha256:").unwrap_or(image);
    if is_id(raw) {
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
                    digest = pull(&reference) => digest?,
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
    service.ports = args
        .publish
        .into_iter()
        .map(|(host, target)| PublishedPort {
            host: Some(host),
            target,
        })
        .collect();
    service.user = args.user;
    service.read_only = args.read_only;
    service.limits.cpus = args.cpus;
    service.limits.memory = args.memory;
    service.program.command = args.command;
    for entry in args.env {
        let pair = if let Some((k, v)) = entry.split_once('=') {
            (k.to_owned(), v.to_owned())
        } else {
            let value = std::env::var(&entry)
                .map_err(|_| format!("missing environment variable {entry}"))?;
            (entry, value)
        };
        service.env.push(pair);
    }
    service
        .labels
        .push(("sh.roka.image".into(), args.image.clone()));
    tokio::pin!(interrupt);
    let Some(id) = launch(service, &args.image, args.rm, &mut interrupt).await? else {
        return Ok(130);
    };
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

pub async fn logs(
    id: &str,
    finished: watch::Receiver<bool>,
    stdout: impl AsyncWrite + Unpin,
    stderr: impl AsyncWrite + Unpin,
) -> Result<()> {
    tokio::try_join!(
        client::copy_log(id, false, stdout, finished.clone()),
        client::copy_log(id, true, stderr, finished)
    )?;
    Ok(())
}

pub async fn id(key: &str) -> Result<String> {
    Ok(client::resolve_task(key).await?)
}

pub async fn list(all: bool) -> Result<String> {
    let mut output = String::new();
    let mut tasks = client::list(&[]).await?;
    tasks.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    writeln!(
        output,
        "{:<12}  {:<20}  {:<12}  {:<24}  PORTS",
        "ID", "NAME", "STATE", "IMAGE"
    )?;
    for task in tasks {
        if !all && task["running"] != true {
            continue;
        }
        let ports = task["ports"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|port| format!("{}->{}", port["host"], port["target"]))
            .collect::<Vec<_>>()
            .join(", ");
        let image = task["labels"]["sh.roka.image"]
            .as_str()
            .or_else(|| task["image"].as_str())
            .unwrap_or("-");
        writeln!(
            output,
            "{:<12.12}  {:<20}  {:<12}  {:<24}  {}",
            task["id"].as_str().unwrap_or_default(),
            task["name"].as_str().unwrap_or_default(),
            task["state"].as_str().unwrap_or_default(),
            image,
            ports
        )?;
    }
    Ok(output)
}
