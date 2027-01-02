use super::{Action, Compose, Result};
use roka_compose::{Container, DownOptions, Plan, UpOptions};
use roka_oci::client;
use std::time::Duration;
use tokio::{
    io::{AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::{mpsc, watch},
    task::JoinSet,
};

pub(crate) async fn run(
    args: Compose,
    mut stdout: impl AsyncWrite + Unpin,
    mut stderr: impl AsyncWrite + Unpin,
    interrupt: impl Future<Output = std::io::Result<()>>,
) -> Result<u8> {
    let foreground = args.foreground();
    let build = args.action.build_mode();
    let plan = args.plan.ok_or("missing Compose plan")?;
    match args.action {
        Action::Config { .. } => return Err("config requires a local file".into()),
        Action::Build { push: true, .. } => {
            for (service, digest) in plan.build_and_push().await? {
                stdout
                    .write_all(format!("{service} {digest}\n").as_bytes())
                    .await?;
            }
        }
        Action::Build { .. } => plan.build().await?,
        Action::Pull { .. } => plan.pull().await?,
        Action::Plan { format, reconcile } => {
            let changes = plan
                .preview(UpOptions {
                    build,
                    force_recreate: reconcile.force_recreate,
                    remove_orphans: reconcile.remove_orphans,
                    ..Default::default()
                })
                .await?;
            if format == "json" {
                stdout.write_all(&serde_json::to_vec(&changes)?).await?;
                stdout.write_all(b"\n").await?;
            } else {
                for change in changes {
                    let line = format!(
                        "{}-{}  {}  {}\n",
                        change.service,
                        change.number,
                        change.action.as_str(),
                        change.reason
                    );
                    stdout.write_all(line.as_bytes()).await?;
                }
            }
        }
        Action::Up {
            wait,
            wait_timeout,
            reconcile,
            ..
        } => {
            let mut warnings = Vec::new();
            let result = plan
                .up_with_warnings(
                    UpOptions {
                        build,
                        wait,
                        force_recreate: reconcile.force_recreate,
                        remove_orphans: reconcile.remove_orphans,
                        timeout: Duration::from_secs(wait_timeout),
                    },
                    |warning| warnings.push(warning),
                )
                .await;
            for warning in warnings {
                stderr
                    .write_all(format!("warning: {warning}\n").as_bytes())
                    .await?;
            }
            let tasks = result?;
            #[cfg(not(feature = "guest"))]
            if tasks.iter().any(|task| !task.ports.is_empty()) {
                let _ = crate::domain::ensure_auto();
            }
            for task in &tasks {
                stderr
                    .write_all(
                        format!("{}  {}  {}\n", task.name, task.state, ports(task)).as_bytes(),
                    )
                    .await?;
            }
            stderr.flush().await?;
            if foreground {
                return attach(&plan, tasks, stdout, stderr, interrupt).await;
            }
        }
        Action::Attach => return attach(&plan, plan.ps().await?, stdout, stderr, interrupt).await,
        Action::Down {
            volumes,
            remove_orphans,
            timeout,
        } => {
            plan.down(DownOptions {
                remove_volumes: volumes,
                remove_orphans,
                timeout: timeout.map(Duration::from_secs),
            })
            .await?
        }
        Action::Start { .. } => {
            plan.start().await?;
            #[cfg(not(feature = "guest"))]
            crate::domain::ensure_if_active().await;
        }
        Action::Stop { timeout, .. } => plan.stop(timeout.map(Duration::from_secs)).await?,
        Action::Restart { timeout, .. } => {
            plan.restart(timeout.map(Duration::from_secs)).await?;
            #[cfg(not(feature = "guest"))]
            crate::domain::ensure_if_active().await;
        }
        Action::Ps {
            all, quiet, format, ..
        } => {
            let mut tasks = plan.ps().await?;
            if !all {
                tasks.retain(|t| t.state == "running" || t.state == "restarting");
            }
            if !quiet && format == "table" {
                stdout.write_all(b"NAME                     SERVICE           STATE         HEALTH        PORTS\n").await?;
            }
            for task in tasks {
                let line = if quiet {
                    task.id
                } else if format == "json" {
                    serde_json::to_string(&task)?
                } else {
                    format!(
                        "{:<24} {:<17} {:<13} {:<13} {}",
                        task.name,
                        task.service,
                        task.state,
                        task.health,
                        ports(&task)
                    )
                };
                stdout.write_all(format!("{line}\n").as_bytes()).await?;
            }
        }
        Action::Logs {
            follow,
            tail,
            since,
            timestamps,
            no_log_prefix,
            ..
        } => {
            logs(
                plan.ps().await?,
                follow,
                client::LogOptions {
                    tail,
                    since,
                    timestamps,
                },
                !no_log_prefix,
                stdout,
                stderr,
            )
            .await?
        }
        Action::Port {
            index,
            private_port,
            protocol,
            ..
        } => {
            let task = replica(&plan, index).await?;
            let ports = if protocol == "udp" {
                &task.udp_ports
            } else {
                &task.ports
            };
            let (port, _) = ports
                .iter()
                .find(|(_, target)| *target == private_port)
                .ok_or("port is not published")?;
            stdout
                .write_all(format!("127.0.0.1:{port}\n").as_bytes())
                .await?;
        }
        Action::Exec { index, command, .. } => {
            let task = replica(&plan, index).await?;
            let output = client::exec_container(task.id, command).await?;
            stdout
                .write_all(output["stdout"].as_str().unwrap_or_default().as_bytes())
                .await?;
            stderr
                .write_all(output["stderr"].as_str().unwrap_or_default().as_bytes())
                .await?;
            stdout.flush().await?;
            stderr.flush().await?;
            return Ok(output["exit_code"]
                .as_u64()
                .and_then(|v| v.try_into().ok())
                .unwrap_or(1));
        }
    }
    Ok(0)
}

async fn replica(plan: &Plan, index: u32) -> Result<Container> {
    plan.ps()
        .await?
        .into_iter()
        .find(|t| t.number == index && t.state == "running")
        .ok_or_else(|| format!("no running replica {index}").into())
}

fn ports(task: &Container) -> String {
    task.ports
        .iter()
        .map(|(host, target)| format!("127.0.0.1:{host}->{target}/tcp"))
        .chain(
            task.udp_ports
                .iter()
                .map(|(host, target)| format!("127.0.0.1:{host}->{target}/udp")),
        )
        .collect::<Vec<_>>()
        .join(", ")
}

async fn attach(
    plan: &Plan,
    tasks: Vec<Container>,
    stdout: impl AsyncWrite + Unpin,
    stderr: impl AsyncWrite + Unpin,
    interrupt: impl Future<Output = std::io::Result<()>>,
) -> Result<u8> {
    tokio::select! {
        result = logs(tasks, true, Default::default(), true, stdout, stderr) => {
            result?;
            Ok(0)
        }
        signal = interrupt => {
            signal?;
            plan.stop(None).await?;
            Ok(130)
        }
    }
}

// Forward both rings concurrently. Bound every queue and chunk so that a
// quiet service cannot stall other readers and slow terminals exert backpressure.
async fn logs(
    tasks: Vec<Container>,
    follow: bool,
    options: client::LogOptions,
    prefix: bool,
    mut stdout: impl AsyncWrite + Unpin,
    mut stderr: impl AsyncWrite + Unpin,
) -> Result<()> {
    let mut jobs = JoinSet::new();
    let (tx, mut rx) = mpsc::channel(16);
    for task in tasks {
        let (done, finished) = watch::channel(!follow);
        if follow {
            let id = task.id.clone();
            jobs.spawn(async move {
                client::wait(&id).await?;
                done.send_replace(true);
                Ok::<_, String>(())
            });
        }
        for error in [false, true] {
            let (mut reader, writer) = tokio::io::duplex(16384);
            let id = task.id.clone();
            let finished = finished.clone();
            let tx = tx.clone();
            let label = format!("{}-{} | ", task.service, task.number);
            jobs.spawn(
                async move { client::copy_logs(&id, error, writer, finished, options).await },
            );
            jobs.spawn(async move {
                let mut buf = [0; 8192];
                let mut start = true;
                loop {
                    let n = reader.read(&mut buf).await.map_err(|e| e.to_string())?;
                    if n == 0 {
                        return Ok(());
                    }
                    let mut bytes = vec![];
                    for part in buf[..n].split_inclusive(|c| *c == b'\n') {
                        if prefix && start {
                            bytes.extend_from_slice(label.as_bytes());
                        }
                        bytes.extend_from_slice(part);
                        start = part.ends_with(b"\n");
                    }
                    tx.send((error, bytes))
                        .await
                        .map_err(|_| "closed log stream")?;
                }
            });
        }
    }
    drop(tx);
    while !jobs.is_empty() || !rx.is_empty() {
        tokio::select! {
            Some(result) = jobs.join_next(), if !jobs.is_empty() => result??,
            Some((error, bytes)) = rx.recv() => {
                if error {
                    stderr.write_all(&bytes).await?;
                    stderr.flush().await?;
                } else {
                    stdout.write_all(&bytes).await?;
                    stdout.flush().await?;
                }
            }
        }
    }
    Ok(())
}
