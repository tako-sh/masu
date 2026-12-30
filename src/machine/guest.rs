use super::*;
use std::{
    net::Ipv4Addr,
    os::fd::{AsFd, FromRawFd, IntoRawFd},
    process::Stdio,
    time::Duration,
};
use tokio::{
    net::{TcpStream, UnixStream},
    process::Child,
    time::timeout,
};

async fn state() -> io::Result<State> {
    let list = masu_oci::client::list(&[]).await.map_err(Error::other)?;
    let mut state = State {
        containers: list.len(),
        ..State::default()
    };
    for task in list {
        for port in task["ports"].as_array().into_iter().flatten() {
            if let Some(n) = port["host"].as_u64().and_then(|v| u16::try_from(v).ok()) {
                state.ports.push(n);
            }
        }
    }
    Ok(state)
}

async fn output(stream: &mut UnixStream, child: &mut Child) -> io::Result<()> {
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let (mut out, mut err) = ([0; 16384], [0; 16384]);
    let (mut a, mut b) = (true, true);
    while a || b {
        tokio::select! {
            n = stdout.read(&mut out), if a => {
                let n=n?;
                a=n!=0;
                if a { frame(stream,STDOUT,&out[..n]).await?; }
            },
            n = stderr.read(&mut err), if b => {
                let n=n?;
                b=n!=0;
                if b { frame(stream,STDERR,&err[..n]).await?; }
            },
            signal = stream.read_u8() => {
                if signal? != 3 { return Err(Error::other("invalid interrupt")); }
                interrupt(child);
            }
        }
    }
    let status = child.wait().await?;
    frame(stream, EXIT, &[status.code().unwrap_or(1) as u8]).await
}

fn interrupt(child: &Child) {
    if let Some(pid) = child.id() {
        // SAFETY: this is our unreaped child in its own process group.
        unsafe {
            libc::kill(-(pid as i32), libc::SIGINT);
        }
    }
}

async fn execute(mut stream: UnixStream, cmd: Command) -> io::Result<()> {
    let mut child = tokio::process::Command::new(std::env::current_exe()?)
        .arg("__masu-child")
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&serde_json::to_vec(&cmd)?)
        .await?;
    let result = output(&mut stream, &mut child).await;
    if result.is_err() {
        interrupt(&child);
        let _ = timeout(Duration::from_secs(15), child.wait()).await;
    }
    result
}

pub(super) async fn serve() -> io::Result<()> {
    // Accept=yes supplies one connected vsock on stdin. Check the actual
    // peer before decoding anything, including local connections in Linux.
    let mut peer: libc::sockaddr_vm = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of_val(&peer) as libc::socklen_t;
    // SAFETY: peer and len are writable for the supplied length.
    let ok = unsafe { libc::getpeername(0, (&raw mut peer).cast(), &mut len) };
    if ok != 0 || peer.svm_family as i32 != libc::AF_VSOCK || peer.svm_cid != libc::VMADDR_CID_HOST
    {
        return Err(Error::other("expected a host vsock peer"));
    }
    let fd = io::stdin().as_fd().try_clone_to_owned()?;
    // SAFETY: an owned connected stream socket. Only use stream I/O.
    let raw = unsafe { std::os::unix::net::UnixStream::from_raw_fd(fd.into_raw_fd()) };
    raw.set_nonblocking(true)?;
    let mut stream = UnixStream::from_std(raw)?;
    let request = timeout(Duration::from_secs(15), receive(&mut stream)).await??;
    match request {
        Request::Execute(command) => execute(stream, *command).await,
        Request::State => send(&mut stream, &state().await?).await,
        Request::Forward(port) => {
            if port < 1024 || !state().await?.ports.contains(&port) {
                return Err(Error::other("port is not published"));
            }
            let mut tcp = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
            tokio::io::copy_bidirectional(&mut stream, &mut tcp).await?;
            Ok(())
        }
    }
}
