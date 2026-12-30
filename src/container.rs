use crate::Result;
use crate::cli::RunArgs;
use masu_builder::ImageRef;
use masu_oci::{
    client,
    service::{PublishedPort, Service},
};
use serde_json::Value;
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

async fn image_id(image: &str) -> Result<String> {
    let raw = image.strip_prefix("sha256:").unwrap_or(image);
    if is_id(raw) {
        return Ok(format!("sha256:{raw}"));
    }
    let reference = ImageRef::parse(image)?.canonical_name();
    match client::inspect_image(&client::local_tag(&reference)).await {
        Ok(info) => {
            let id = info["Id"]
                .as_str()
                .filter(|id| is_id(id))
                .ok_or("invalid image ID from runtime")?;
            Ok(format!("sha256:{id}"))
        }
        Err(err) if err == "image not found" => pull(&reference).await,
        Err(err) => Err(err.into()),
    }
}

fn default_name() -> Result<String> {
    let mut bytes = [0; 6];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(format!("masu-{}", hex::encode(bytes)))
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
    service.image = image_id(&args.image).await?;
    service.labels.push(("sh.masu.image".into(), args.image));
    let id = client::create(service).await?;
    if let Err(err) = client::start(&id).await {
        // A lost start response can mean the process is already live.
        if let Ok(info) = client::inspect(&id).await
            && info["state"] == "created"
        {
            let _ = client::remove(&id).await;
        }
        return Err(format!("starting {name} ({id}): {err}").into());
    }
    if args.detach {
        stdout.write_all(format!("{id}\n").as_bytes()).await?;
        stdout.flush().await?;
        return Ok(0);
    }
    let (done, finished) = watch::channel(false);
    let wait = async {
        let exit = tokio::select! {
            status=client::wait(&id)=>status,
            signal=interrupt=>async {
                signal.map_err(|e|e.to_string())?;
                client::stop(&id,10).await?;
                client::wait(&id).await
            }.await
        };
        done.send_replace(true);
        exit
    };
    let (exit, printed) = tokio::join!(wait, logs(&id, finished, stdout, stderr));
    let exit = exit?;
    if args.rm {
        client::remove(&id).await?;
    }
    printed?;
    Ok(u8::try_from(exit).unwrap_or(1))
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

fn resolve(tasks: &[Value], key: &str) -> Result<String> {
    let mut matches = tasks.iter().filter_map(|v| {
        let id = v["id"].as_str()?;
        (v["name"] == key || id.starts_with(key)).then_some(id)
    });
    let Some(id) = matches.next() else {
        return Err(format!("no such container: {key}").into());
    };
    if key.is_empty() || matches.next().is_some() {
        return Err(format!("ambiguous container: {key}").into());
    }
    Ok(id.to_owned())
}

pub async fn id(key: &str) -> Result<String> {
    resolve(&client::list(&[]).await?, key)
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
        let image = task["labels"]["sh.masu.image"]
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn names_and_short_ids_must_resolve_unambiguously() {
        let tasks = [
            json!({"id":"123ab","name":"web"}),
            json!({"id":"123cd","name":"worker"}),
        ];
        assert_eq!(resolve(&tasks, "web").unwrap(), "123ab");
        assert_eq!(resolve(&tasks, "123c").unwrap(), "123cd");
        assert!(resolve(&tasks, "123").is_err());
        assert!(resolve(&tasks, "missing").is_err());
    }
}
