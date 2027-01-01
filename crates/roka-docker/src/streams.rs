//! Docker attaches and begins a wait before starting a foreground container.
//! Subscribe before sending headers, then drain Roka's retained output on exit.
use crate::{api::*, resources::fresh_id};
use hyper::{Request, body::Incoming};
use hyper_util::rt::TokioIo;
use roka_oci::{client, observe::TaskState};
use serde_json::json;
use std::{
    io,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream};
use tokio::sync::watch;

const MUX: &str = "application/vnd.docker.multiplexed-stream";

async fn complete(mut changes: client::Watch, removed: bool) -> std::result::Result<i32, String> {
    let mut code = None;
    loop {
        let current = changes.current();
        if current.state == TaskState::Exited {
            code = current.exit_code;
            if !removed {
                break;
            }
        }
        if current.state == TaskState::Removed {
            break;
        }
        if changes
            .next_event()
            .await
            .map_err(|e| e.to_string())?
            .is_none()
        {
            break;
        }
    }
    code.ok_or_else(|| "task removed before exit".into())
}

pub async fn wait(id: String, q: &Query) -> Result<Reply> {
    let removed = match q.get("condition") {
        "" | "not-running" | "next-exit" => false,
        "removed" => true,
        _ => return Err(bad("invalid wait condition")),
    };
    let watch = client::watch(&id).await.map_err(|e| e.to_string())?;
    let (mut writer, response) = stream("application/json");
    tokio::spawn(async move {
        let result = tokio::select! {
            result=complete(watch,removed)=>result,
            _=writer.read_u8()=>return,
        };
        let json = match result {
            Ok(status) => json!({"StatusCode":status}),
            Err(message) => json!({"StatusCode":-1,"Error":{"Message":message}}),
        };
        let _ = writer.write_all(json.to_string().as_bytes()).await;
    });
    Ok(response)
}

fn upgrade(req: &mut Request<Incoming>) -> Result<(DuplexStream, Reply)> {
    if !req.headers().contains_key("upgrade") {
        return Err(bad("expected a Docker TCP upgrade"));
    }
    let upgraded = hyper::upgrade::on(req);
    let (writer, mut reader) = tokio::io::duplex(65536);
    tokio::spawn(async move {
        if let Ok(stream) = upgraded.await {
            let _ = tokio::io::copy_bidirectional(&mut TokioIo::new(stream), &mut reader).await;
        }
    });
    let mut response = fixed(101, "application/vnd.docker.raw-stream", vec![]);
    response
        .headers_mut()
        .insert("connection", "Upgrade".parse().unwrap());
    response
        .headers_mut()
        .insert("upgrade", "tcp".parse().unwrap());
    Ok((writer, response))
}

async fn frame(out: &mut (impl AsyncWrite + Unpin), kind: u8, bytes: &[u8]) -> io::Result<()> {
    out.write_all(&[kind, 0, 0, 0]).await?;
    out.write_u32(bytes.len() as u32).await?;
    out.write_all(bytes).await
}
pub async fn output(
    req: &mut Request<Incoming>,
    id: String,
    q: &Query,
    attach: bool,
) -> Result<Reply> {
    if q.flag("stdin") {
        return Err(unsupported("interactive container attachment"));
    }
    let follow = if attach {
        q.flag("stream")
    } else {
        q.flag("follow")
    };
    let tail = match q.get("tail") {
        "" | "all" => None,
        n => Some(n.parse().map_err(|_| bad("invalid tail count"))?),
    };
    let watch = if follow {
        Some(client::watch(&id).await.map_err(|e| e.to_string())?)
    } else {
        None
    };
    let (out, response) = if attach && req.headers().contains_key("upgrade") {
        upgrade(req)?
    } else {
        stream(MUX)
    };
    let (done, finished) = watch::channel(!follow);
    let mut readers = vec![];
    for (name, kind) in [("stdout", 1u8), ("stderr", 2)] {
        if q.flag(name) {
            let (writer, reader) = tokio::io::duplex(32768);
            let id = id.clone();
            let rx = finished.clone();
            tokio::spawn(async move {
                let _ = client::copy_log_tail(&id, kind == 2, writer, rx, tail).await;
            });
            readers.push((kind, reader));
        }
    }
    let out = Arc::new(tokio::sync::Mutex::new(out));
    let mut tasks = tokio::task::JoinSet::new();
    for (kind, mut reader) in readers {
        let output = out.clone();
        tasks.spawn(async move {
            let mut buf = [0; 16384];
            while let Ok(n @ 1..) = reader.read(&mut buf).await {
                if frame(&mut *output.lock().await, kind, &buf[..n])
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });
    }
    tokio::spawn(async move {
        if let Some(watch) = watch {
            tokio::select! {
                _=complete(watch,false)=>{},
                _=tasks.join_next()=>return,
            }
        }
        done.send_replace(true);
        while tasks.join_next().await.is_some() {}
    });
    Ok(response)
}

pub struct Exec {
    task: String,
    cmd: Vec<String>,
    tty: bool,
    stdin: bool,
    started: bool,
    code: Option<u8>,
    created: Instant,
}
pub async fn new_exec(engine: &Engine, task: String, req: &mut Request<Incoming>) -> Result<Reply> {
    let v = body(req).await?;
    if v["Privileged"] == true
        || !string(&v, "User").is_empty()
        || !string(&v, "WorkingDir").is_empty()
        || !array(&v["Env"]).is_empty()
    {
        return Err(unsupported("exec overrides"));
    }
    let cmd = strings(&v["Cmd"])?;
    if cmd.is_empty() {
        return Err(bad("missing exec command"));
    }
    let id = fresh_id()?;
    let mut execs = engine.execs.lock().await;
    execs.retain(|_, e| {
        e.started && e.code.is_none() || e.created.elapsed() < Duration::from_secs(600)
    });
    if execs.len() >= 1024 {
        return Err(conflict("too many pending execs"));
    }
    execs.insert(
        id.clone(),
        Exec {
            task,
            cmd,
            tty: v["Tty"] == true,
            stdin: v["AttachStdin"] == true,
            started: false,
            code: None,
            created: Instant::now(),
        },
    );
    Ok(reply(201, json!({"Id":id})))
}

pub async fn exec(
    engine: Arc<Engine>,
    id: &str,
    method: &str,
    action: &str,
    req: &mut Request<Incoming>,
) -> Result<Reply> {
    let mut execs = engine.execs.lock().await;
    let e = execs.get_mut(id).ok_or_else(|| missing("unknown exec"))?;
    match (method, action) {
        ("GET", "json") => Ok(reply(
            200,
            json!({"ID":id,"ContainerID":e.task,"Running":e.started&&e.code.is_none(),"ExitCode":e.code}),
        )),
        ("POST", "start") => {
            if e.started {
                return Err(conflict("exec already started"));
            }
            let config = body(req).await?;
            if config["Detach"] == true {
                return Err(unsupported("detached exec"));
            }
            let (mut io, response) = upgrade(req)?;
            let tty = e.tty;
            let stdin = e.stdin;
            let cmd = std::mem::take(&mut e.cmd);
            e.started = true;
            let task = e.task.clone();
            let id = id.to_owned();
            drop(execs);
            tokio::spawn(async move {
                let code = match client::exec_stream(task, cmd, tty.then_some((24, 80))).await {
                    Ok(mut stream) => exchange(&mut io, &mut stream, tty, stdin)
                        .await
                        .unwrap_or(1),
                    Err(_) => 1,
                };
                if let Some(e) = engine.execs.lock().await.get_mut(&id) {
                    e.code = Some(code);
                }
            });
            Ok(response)
        }
        _ => Err(unsupported("this exec operation")),
    }
}

// Roka's private exec transport uses a one-byte channel and a u32 length.
async fn exchange(
    io: &mut DuplexStream,
    socket: &mut tokio::net::UnixStream,
    tty: bool,
    stdin: bool,
) -> io::Result<u8> {
    let (mut input, mut output) = tokio::io::split(io);
    let (mut reader, mut writer) = socket.split();
    let send = async {
        let mut buf = [0; 16384];
        loop {
            let n = if stdin {
                input.read(&mut buf).await?
            } else {
                0
            };
            writer.write_u8(if n == 0 { 4 } else { 0 }).await?;
            writer.write_u32(n as u32).await?;
            if n == 0 {
                return std::future::pending::<io::Result<u8>>().await;
            }
            writer.write_all(&buf[..n]).await?;
        }
    };
    let receive = async {
        let mut buf = [0; 65536];
        loop {
            let kind = reader.read_u8().await?;
            let n = reader.read_u32().await? as usize;
            let bytes = buf
                .get_mut(..n)
                .ok_or_else(|| io::Error::other("invalid exec frame"))?;
            reader.read_exact(bytes).await?;
            match kind {
                3 if n == 1 => return Ok(bytes[0]),
                1 | 2 | 7 => {
                    if tty {
                        output.write_all(bytes).await?
                    } else {
                        frame(&mut output, if kind == 1 { 1 } else { 2 }, bytes).await?
                    }
                }
                _ => return Err(io::Error::other("invalid exec frame")),
            }
        }
    };
    // A short exec may finish before the stdin EOF frame is delivered.
    // Drain its queued output and exit status even when that write races.
    tokio::pin!(receive);
    tokio::select! {
        result=&mut receive=>result,
        result=send=>match result {
            Err(e) if matches!(e.kind(),io::ErrorKind::BrokenPipe|io::ErrorKind::ConnectionReset)=>receive.await,
            other=>other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn exec_forwards_eof_and_separates_output_streams_from_exit_code() {
        let (mut app, mut api) = tokio::io::duplex(128);
        let (mut socket, mut runtime) = tokio::net::UnixStream::pair().unwrap();
        let executor =
            tokio::spawn(async move { exchange(&mut api, &mut socket, false, false).await });
        let mut eof = [0; 5];
        runtime.read_exact(&mut eof).await.unwrap();
        assert_eq!(eof, [4, 0, 0, 0, 0]);
        runtime
            .write_all(&[1, 0, 0, 0, 1, b'a', 2, 0, 0, 0, 1, b'b', 3, 0, 0, 0, 1, 42])
            .await
            .unwrap();
        let mut data = vec![];
        app.read_to_end(&mut data).await.unwrap();
        assert_eq!(
            data,
            [1, 0, 0, 0, 0, 0, 0, 1, b'a', 2, 0, 0, 0, 0, 0, 0, 1, b'b']
        );
        assert_eq!(executor.await.unwrap().unwrap(), 42);
    }
}
