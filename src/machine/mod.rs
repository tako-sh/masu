//! The Mac side never interprets shell text. Commands cross the private VM
//! boundary as typed messages. Only the requested environment is included.
use crate::Command;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::io::{self, Error};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

#[cfg(all(feature = "guest", target_os = "linux"))]
mod guest;
#[cfg(any(target_os = "macos", test))]
#[cfg_attr(all(test, target_os = "linux"), allow(dead_code))]
pub(crate) mod host;

#[cfg(target_os = "macos")]
#[derive(clap::Subcommand, Clone, Serialize, Deserialize)]
pub(crate) enum Action {
    Start,
    Status,
    Stop,
    /// Return unused data disk blocks to the host when discard is supported
    Reclaim,
    /// Forward guest traffic to selected Mac loopback ports until Ctrl+C
    HostAccess {
        #[arg(required = true, value_name = "PORT[/udp]")]
        ports: Vec<roka_oci::host::HostPort>,
    },
    /// Serve the optional Docker API at ~/.roka/docker.sock until Ctrl+C
    Docker,
}

#[derive(Serialize, Deserialize)]
enum Request {
    Execute(Box<Command>),
    State,
    Tasks,
    Memory,
    Reclaim,
    Docker,
    Forward(u16),
    BindEvents,
    Host(roka_oci::host::HostRequest),
}

#[derive(Serialize, Deserialize, Default)]
struct State {
    containers: usize,
    ports: Vec<u16>,
    /// Only listeners requested by the project being started. Older snapshots
    /// still describe all active leases for cleanup.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    compose_ports: Vec<u16>,
}

#[derive(Serialize, Deserialize)]
struct GuestMemory {
    total_kib: u64,
    available_kib: u64,
}

// An EOF on either side ends a session. A logical stdin EOF travels in a
// frame and keeps the reverse channel open for the final output and status.
async fn relay_session(
    client: &mut tokio::net::UnixStream,
    runtime: &mut tokio::net::UnixStream,
) -> io::Result<()> {
    let (mut ci, mut co) = client.split();
    let (mut ri, mut ro) = runtime.split();
    tokio::select! {
        result = tokio::io::copy(&mut ci, &mut ro) => result.map(|_| ()),
        result = tokio::io::copy(&mut ri, &mut co) => result.map(|_| ()),
    }
}

fn changes_ports(cmd: &Command) -> bool {
    matches!(cmd, Command::Run(args) if !args.publish.is_empty())
        || matches!(cmd, Command::Rm { .. })
        || matches!(cmd, Command::Compose(args) if args.changes_ports())
}

const READ_PORTS: u8 = 4;
const MAX_FRAME: usize = 1024 * 1024;
// Larger frames amortize framing, syscalls and task wakeups on bulk output.
const STREAM_CHUNK: usize = 512 * 1024;
const STDOUT: u8 = 1;
const STDERR: u8 = 2;
const EXIT: u8 = 3;

async fn write_bytes(stream: &mut (impl AsyncWrite + Unpin), bytes: &[u8]) -> io::Result<()> {
    if bytes.len() > MAX_FRAME {
        return Err(Error::other("machine request too large"));
    }
    stream.write_u32(bytes.len() as u32).await?;
    stream.write_all(bytes).await
}

async fn read_bytes(stream: &mut (impl AsyncRead + Unpin)) -> io::Result<Vec<u8>> {
    let len = stream.read_u32().await? as usize;
    if len > MAX_FRAME {
        return Err(Error::other("invalid machine frame length"));
    }
    let mut data = vec![0; len];
    stream.read_exact(&mut data).await?;
    Ok(data)
}

async fn send(stream: &mut (impl AsyncWrite + Unpin), value: &impl Serialize) -> io::Result<()> {
    write_bytes(stream, &serde_json::to_vec(value)?).await
}

async fn receive<T: DeserializeOwned>(stream: &mut (impl AsyncRead + Unpin)) -> io::Result<T> {
    Ok(serde_json::from_slice(&read_bytes(stream).await?)?)
}

async fn frame(stream: &mut (impl AsyncWrite + Unpin), channel: u8, data: &[u8]) -> io::Result<()> {
    stream.write_u8(channel).await?;
    write_bytes(stream, data).await
}

#[cfg(any(target_os = "macos", all(target_os = "linux", feature = "guest")))]
pub(crate) fn internal() -> Option<crate::Result<std::process::ExitCode>> {
    let arg = std::env::args_os().nth(1)?;
    #[cfg(target_os = "linux")]
    if arg == "__roka-child" {
        // The build helper can stream its inherited stdout and stderr without
        // redirecting the shared agent’s descriptors. No secrets on argv.
        return Some(
            serde_json::from_reader(std::io::stdin().take(MAX_FRAME as u64))
                .map_err(Into::into)
                .and_then(crate::execute),
        );
    }
    #[cfg(target_os = "macos")]
    use host::serve;
    #[cfg(target_os = "linux")]
    use {guest::serve, std::io::Read};
    let expected = if cfg!(target_os = "macos") {
        "__roka-host"
    } else {
        "__roka-guest"
    };
    if arg != expected {
        return None;
    }
    Some(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .and_then(|rt| rt.block_on(serve()))
            .map(|()| std::process::ExitCode::SUCCESS)
            .map_err(Into::into),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn framing_preserves_binary_logs_and_rejects_oversized_requests() {
        let mut bytes = vec![];
        frame(&mut bytes, STDOUT, &[0, 255, 10]).await.unwrap();
        frame(&mut bytes, EXIT, &[17]).await.unwrap();
        let mut input = &bytes[..];
        assert_eq!(input.read_u8().await.unwrap(), STDOUT);
        assert_eq!(read_bytes(&mut input).await.unwrap(), [0, 255, 10]);
        assert_eq!(input.read_u8().await.unwrap(), EXIT);
        assert_eq!(read_bytes(&mut input).await.unwrap(), [17]);
        assert!(read_bytes(&mut &u32::MAX.to_be_bytes()[..]).await.is_err());
        assert!(read_bytes(&mut &[0, 0, 0, 4, 0][..]).await.is_err());
    }
}
