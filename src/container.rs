use crate::Result;
use clap::Args;
use masu_builder::ImageRef;
use masu_oci::{
    client,
    service::{PublishedPort, Service},
};
use serde_json::Value;
use std::{io::Read, process::ExitCode};
use tokio::sync::watch;

#[derive(Args)]
pub struct RunArgs {
    /// Leave the container running in the background
    #[arg(short, long)]
    detach: bool,
    /// Remove the container after it exits
    #[arg(long, conflicts_with = "detach")]
    rm: bool,
    /// Assign a container name
    #[arg(long)]
    name: Option<String>,
    /// Forward a loopback TCP port (repeatable)
    #[arg(short,long,value_name="HOST:CONTAINER",value_parser=port)]
    publish: Vec<PublishedPort>,
    /// Set an environment variable or inherit it by name
    #[arg(short, long, value_name = "KEY[=VALUE]")]
    env: Vec<String>,
    /// Override the image user
    #[arg(short, long)]
    user: Option<String>,
    /// Limit memory, e.g. 512m
    #[arg(short, long)]
    memory: Option<String>,
    /// Limit the number of CPUs, e.g. 0.5
    #[arg(long)]
    cpus: Option<String>,
    /// Make the container root filesystem read-only
    #[arg(long)]
    read_only: bool,
    /// Local image ID or registry reference
    image: String,
    /// Override the image command and its arguments
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    command: Vec<String>,
}

fn port(value: &str) -> std::result::Result<PublishedPort, String> {
    let parse = |s: &str| {
        s.parse::<u16>()
            .ok()
            .filter(|n| *n != 0)
            .ok_or("expected TCP port 1-65535")
    };
    let (host, target) = value.split_once(':').ok_or("expected HOST:CONTAINER")?;
    Ok(PublishedPort {
        host: Some(parse(host)?),
        target: parse(target)?,
    })
}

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

pub async fn run(args: RunArgs) -> Result<ExitCode> {
    let name = match args.name {
        Some(name) => name,
        None => default_name()?,
    };
    let mut service = Service::new(&args.image, Some(&name));
    service.ports = args.publish;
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
        println!("{id}");
        return Ok(ExitCode::SUCCESS);
    }
    let (done, finished) = watch::channel(false);
    let wait = async {
        let exit = tokio::select! {
            status=client::wait(&id)=>status,
            signal=tokio::signal::ctrl_c()=>async {
                signal.map_err(|e|e.to_string())?;
                client::stop(&id,10).await?;
                client::wait(&id).await
            }.await
        };
        done.send_replace(true);
        exit
    };
    let (exit, printed) = tokio::join!(wait, logs(&id, finished));
    let exit = exit?;
    if args.rm {
        client::remove(&id).await?;
    }
    printed?;
    Ok(ExitCode::from(u8::try_from(exit).unwrap_or(1)))
}

pub async fn logs(id: &str, finished: watch::Receiver<bool>) -> Result<()> {
    tokio::try_join!(
        client::copy_log(id, false, tokio::io::stdout(), finished.clone()),
        client::copy_log(id, true, tokio::io::stderr(), finished)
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

pub async fn list(all: bool) -> Result<()> {
    let mut tasks = client::list(&[]).await?;
    tasks.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    println!(
        "{:<12}  {:<20}  {:<12}  {:<24}  PORTS",
        "ID", "NAME", "STATE", "IMAGE"
    );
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
        println!(
            "{:<12.12}  {:<20}  {:<12}  {:<24}  {}",
            task["id"].as_str().unwrap_or_default(),
            task["name"].as_str().unwrap_or_default(),
            task["state"].as_str().unwrap_or_default(),
            image,
            ports
        );
    }
    Ok(())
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
    #[test]
    fn publish_requires_two_nonzero_tcp_ports() {
        assert_eq!(port("8080:80").unwrap().host, Some(8080));
        for bad in ["0:80", "80:65536", "-1:40", "9000", "1:2:3"] {
            assert!(port(bad).is_err())
        }
    }
}
