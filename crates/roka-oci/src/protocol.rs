//! Single request per connection. Control messages carry secrets and are never logged.
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{io, path::PathBuf};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
};

// Increment when the CLI and supervisor would disagree on launch semantics.
// The package version and on-disk task format evolve independently.
pub(crate) const VERSION: u32 = 4;

#[derive(Debug, Deserialize, Serialize)]
pub struct RuntimeInfo {
    pub backend: String,
    pub version: String,
    pub protocol: u32,
    /// Tasks whose ownership could not be reconciled during recovery or cleanup.
    #[serde(default)]
    pub quarantined: Vec<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub enum LaunchResult {
    Started(String),
    MissingTag,
}

#[derive(Debug, Deserialize, Serialize)]
#[non_exhaustive]
pub struct TaskSummary {
    pub id: String,
    pub name: String,
    pub state: String,
    pub image: String,
    /// Only the labels used for local HTTP discovery. Other labels remain private to inspect.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub routing_labels: std::collections::BTreeMap<String, String>,
    /// Published TCP (host, target) port pairs.
    pub ports: Vec<(u16, u16)>,
    /// Published UDP (host, target) port pairs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub udp_ports: Vec<(u16, u16)>,
}

impl TaskSummary {
    /// Construct an inventory entry without published ports or routing labels.
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        state: impl Into<String>,
        image: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            state: state.into(),
            image: image.into(),
            ports: Vec::new(),
            udp_ports: Vec::new(),
            routing_labels: Default::default(),
        }
    }
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct ImageSummary {
    pub id: String,
    pub digest: String,
    pub tags: Vec<String>,
    pub allocated_bytes: u64,
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct PrunableImage {
    /// Full sha256 config ID, suitable for an explicit keep pin.
    pub id: String,
    /// Allocated root filesystem bytes measured at publication.
    pub allocated_bytes: u64,
}

#[derive(Deserialize, Serialize)]
pub(crate) enum Request {
    // Require a controller that can check readiness inside the task network.
    CheckRuntimeWithTcp,
    RuntimeInfo,
    Create {
        protocol: u32,
        service: Box<crate::service::Service>,
    },
    Launch {
        protocol: u32,
        service: Box<crate::service::Service>,
        auto_remove: bool,
    },
    Start(String),
    Wait(String),
    Stop(String, u64),
    Terminate(String),
    Remove(String),
    RemoveStopped(String),
    Inspect(String),
    Health(String),
    Watch(String),
    Stats(Vec<String>),
    ProbeHttp {
        id: String,
        host_port: u16,
        probe: Box<crate::probe::HttpProbe>,
    },
    ProbeTcp {
        id: String,
        host_port: u16,
    },
    List(Vec<String>),
    Ps {
        all: bool,
    },
    ResolveTask(String),
    MachineState,
    ForwardPort(u16),
    Import(PathBuf, String),
    ImportLayout(PathBuf, String, String),
    Prestage(PathBuf, String, String, bool),
    ReuseImage(String, Option<String>),
    Pull(String, Option<String>),
    Tag(String, String),
    Volumes,
    RemoveVolume(String),
    BackupVolume(String),
    RestoreVolume(String, u64),
    Images,
    Image(String),
    Push(String, String),
    Save(String),
    Load(PathBuf),
    Evict(String),
    Gc(Vec<String>),
    PruneImages {
        keep: Vec<String>,
        apply: bool,
    },
    CommitInstall(String),
    HasInstall {
        key: String,
        image: String,
        scope: String,
    },
    GcInstalls(Vec<String>),
    Assets(String, String),
    Exec(String, Vec<String>, Vec<u8>),
    ExecContainer(String, Vec<String>),
    ExecStream {
        key: String,
        args: Vec<String>,
        tty: Option<(u16, u16)>,
    },
}

pub(crate) type Reply = Result<serde_json::Value, String>;
const LIMIT: usize = 16 * 1024 * 1024;

pub(crate) async fn send(stream: &mut UnixStream, msg: &impl Serialize) -> io::Result<()> {
    let bytes = serde_json::to_vec(msg)?;
    if bytes.len() > LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Runtime control message too large",
        ));
    }
    stream.write_u32(bytes.len() as u32).await?;
    stream.write_all(&bytes).await
}
pub(crate) async fn receive<T: DeserializeOwned>(stream: &mut UnixStream) -> io::Result<T> {
    let size = stream.read_u32().await? as usize;
    if size > LIMIT {
        return Err(io::Error::other("Runtime control message too large"));
    }
    let mut bytes = vec![0; size];
    stream.read_exact(&mut bytes).await?;
    serde_json::from_slice(&bytes).map_err(|_| io::Error::other("Invalid runtime message"))
}

// Receive a port and a duplicated stream descriptor in one message. The
// supervisor uses this for the guest bridge's direct published-port relay.
#[cfg(target_os = "linux")]
pub(crate) async fn receive_forward(
    stream: &mut UnixStream,
) -> io::Result<(u16, std::os::fd::OwnedFd)> {
    use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, recvmsg};
    use std::os::fd::{AsFd, OwnedFd};
    use tokio::io::Interest;
    let mut header = [0u8; 2];
    let mut read = 0;
    let mut descriptor: Option<OwnedFd> = None;
    while read < 2 || descriptor.is_none() {
        stream.readable().await?;
        let got = stream.try_io(Interest::READABLE, || {
            let mut space = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
            let mut control = RecvAncillaryBuffer::new(&mut space);
            let mut iov = [std::io::IoSliceMut::new(&mut header[read..])];
            let count = recvmsg(
                stream.as_fd(),
                &mut iov,
                &mut control,
                RecvFlags::CMSG_CLOEXEC,
            )?
            .bytes;
            for message in control.drain() {
                if let RecvAncillaryMessage::ScmRights(mut fds) = message
                    && descriptor.is_none()
                {
                    descriptor = fds.next();
                }
            }
            Ok::<usize, io::Error>(count)
        })?;
        if got == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "missing forwarded stream",
            ));
        }
        read += got;
    }
    let descriptor = descriptor.expect("received stream descriptor");
    if !matches!(
        rustix::net::sockopt::socket_type(&descriptor)?,
        rustix::net::SocketType::STREAM
    ) {
        return Err(io::Error::other("forwarded descriptor is not a stream"));
    }
    Ok((u16::from_be_bytes(header), descriptor))
}

pub(crate) fn check_peer(stream: &UnixStream) -> io::Result<()> {
    // SO_PEERCRED is translated into the receiving user namespace.
    if stream.peer_cred()?.uid() != unsafe { libc::geteuid() } {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Unexpected runtime peer",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn create_preserves_literal_arguments_and_separates_secret_payloads() {
        let mut service = crate::service::Service::new("image", Some("app"));
        service.program.command = vec![
            "--".into(),
            "--privileged".into(),
            "".into(),
            "a,b=c".into(),
        ];
        service
            .env
            .push(("__ROKA_OCI_SECRET_resource0".into(), "ordinary".into()));
        service.secrets.push(crate::service::Secret {
            target: "/run/config".into(),
            uid: 0,
            gid: 0,
            mode: 0o444,
            value: "private\nvalue".into(),
        });
        let (mut sender, mut receiver) = UnixStream::pair().unwrap();
        send(
            &mut sender,
            &Request::Create {
                protocol: VERSION,
                service: Box::new(service.clone()),
            },
        )
        .await
        .unwrap();
        let Request::Create {
            protocol: VERSION,
            service: decoded,
        } = receive(&mut receiver).await.unwrap()
        else {
            panic!("expected create")
        };
        assert_eq!(*decoded, service);
        assert!(!format!("{decoded:?}").contains("private"));
        #[cfg(target_os = "linux")]
        {
            let spec = crate::spec::Spec::try_from(*decoded).unwrap();
            assert_eq!(spec.env["__ROKA_OCI_SECRET_resource0"], "ordinary");
            assert_eq!(spec.secrets.len(), 1);
            assert!(!spec.options.contains_key("privileged"));
        }
    }

    #[tokio::test]
    async fn framing_refuses_oversize_before_reading_payload() {
        let (mut a, mut b) = UnixStream::pair().unwrap();
        check_peer(&a).unwrap();
        a.write_u32(u32::MAX).await.unwrap();
        assert!(receive::<Request>(&mut b).await.is_err());
    }
}

#[test]
fn installer_probe_requires_task_tcp_probes() {
    // The installer uses the same check on upgrade and rollback.
    assert_ne!(
        serde_json::to_value(Request::CheckRuntimeWithTcp).unwrap(),
        "RuntimeBackend"
    );
    for old in [r#""RuntimeBackend""#, r#""CheckRuntime""#] {
        assert!(serde_json::from_str::<Request>(old).is_err());
    }
}

#[cfg(target_os = "linux")]
pub(crate) use frames::*;
#[cfg(target_os = "linux")]
mod frames {
    use std::io;
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

    pub(crate) const STDIN: u8 = 0;
    pub(crate) const STDOUT: u8 = 1;
    pub(crate) const STDERR: u8 = 2;
    pub(crate) const EXIT: u8 = 3;
    pub(crate) const EOF: u8 = 4;
    pub(crate) const RESIZE: u8 = 5;
    pub(crate) const INTERRUPT: u8 = 6;
    pub(crate) const ERROR: u8 = 7;
    const MAX_FRAME: usize = 65536;

    pub(crate) async fn read_frame(
        reader: &mut (impl AsyncRead + Unpin),
    ) -> io::Result<(u8, Vec<u8>)> {
        let kind = reader.read_u8().await?;
        let length = reader.read_u32().await? as usize;
        if length > MAX_FRAME {
            return Err(io::Error::other("exec frame too large"));
        }
        let mut payload = vec![0; length];
        reader.read_exact(&mut payload).await?;
        Ok((kind, payload))
    }

    pub(crate) async fn write_frame(
        writer: &mut (impl AsyncWrite + Unpin),
        kind: u8,
        data: &[u8],
    ) -> io::Result<()> {
        if data.len() > MAX_FRAME {
            return Err(io::Error::other("exec frame too large"));
        }
        writer.write_u8(kind).await?;
        writer.write_u32(data.len() as u32).await?;
        writer.write_all(data).await
    }
}
