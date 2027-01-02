//! Ordinary ports are confined to IPv4 loopback. Both services must explicitly
//! allow a port before binding a private IPv6 address.
use super::PortProtocol;
use rustix::io::retry_on_intr;
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
};
use std::{
    collections::{HashMap, HashSet},
    io::{self, IoSlice, IoSliceMut, Read, Write},
    mem::MaybeUninit,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, TcpListener, UdpSocket},
    os::{fd::AsFd, unix::net::UnixStream},
    path::Path,
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{Semaphore, mpsc},
    task::JoinSet,
};

pub(super) const SOCKET: &str = "listeners.sock";
const TIMEOUT: Duration = Duration::from_secs(5);
const MAX_FORWARDS: usize = 1024;

const MAX_UDP_PEERS: usize = 256;
const UDP_IDLE: Duration = Duration::from_secs(30);
const MAX_DATAGRAM: usize = 65507;

type Reservations = HashMap<[u8; 32], HashMap<u16, Listener>>;

pub(super) enum Listener {
    Tcp(TcpListener),
    Udp(UdpSocket),
}

impl Listener {
    pub(super) fn local_addr(&self) -> io::Result<SocketAddr> {
        match self {
            Self::Tcp(socket) => socket.local_addr(),
            Self::Udp(socket) => socket.local_addr(),
        }
    }
}
impl AsFd for Listener {
    fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        match self {
            Self::Tcp(socket) => socket.as_fd(),
            Self::Udp(socket) => socket.as_fd(),
        }
    }
}

pub(crate) struct PeerPorts(HashSet<u16>);

impl PeerPorts {
    // Capture the service environment at startup. Client requests and image
    // metadata cannot grant additional ports on either side of the broker.
    pub(crate) fn configured() -> Result<&'static Self, String> {
        static PORTS: OnceLock<Result<PeerPorts, String>> = OnceLock::new();
        PORTS
            .get_or_init(|| match std::env::var("ROKA_PEER_PORTS") {
                Ok(raw) => Self::parse(&raw),
                Err(std::env::VarError::NotPresent) => Self::parse(""),
                Err(_) => Err("Invalid ROKA_PEER_PORTS".into()),
            })
            .as_ref()
            .map_err(Clone::clone)
    }

    fn parse(raw: &str) -> Result<Self, String> {
        let mut ports = HashSet::new();
        if !raw.is_empty() {
            for item in raw.split(',') {
                let port = item
                    .parse::<u16>()
                    .ok()
                    .filter(|&port| port >= 1024 && item.bytes().all(|b| b.is_ascii_digit()))
                    .ok_or(
                        "ROKA_PEER_PORTS must list comma-separated TCP ports from 1024 to 65535",
                    )?;
                if !ports.insert(port) {
                    return Err("Duplicate port in ROKA_PEER_PORTS".into());
                }
            }
        }
        Ok(Self(ports))
    }

    pub(crate) fn allows(&self, ip: Ipv6Addr, host: u16, target: u16) -> bool {
        ip.is_unique_local() && host == target && self.0.contains(&host)
    }
}

fn listener_ip(peer: Option<Ipv6Addr>, port: u16) -> io::Result<IpAddr> {
    match peer {
        None => Ok(Ipv4Addr::LOCALHOST.into()),
        Some(ip)
            if PeerPorts::configured()
                .map_err(io::Error::other)?
                .allows(ip, port, port) =>
        {
            Ok(ip.into())
        }
        _ => Err(io::Error::other(
            "Private listener address or port not allowed",
        )),
    }
}

fn send(
    stream: &impl AsFd,
    reserved: &mut HashMap<u16, Listener>,
    protocol: PortProtocol,
    slot: u16,
    port: u16,
    peer: Option<Ipv6Addr>,
) -> io::Result<()> {
    let ip = listener_ip(peer, port)?;
    if (1..1024).contains(&port) {
        return Err(io::Error::other("privileged port"));
    }
    let socket = match reserved.entry(slot) {
        std::collections::hash_map::Entry::Vacant(entry) => {
            if protocol == PortProtocol::Udp {
                let socket = UdpSocket::bind((ip, port))?;
                socket.set_nonblocking(true)?;
                entry.insert(Listener::Udp(socket))
            } else {
                let socket = TcpListener::bind((ip, port))?;
                // The proxy can release an entire cold-start queue at once.
                // Linux lets listen() resize a bound listener. The standard
                // 128-entry backlog otherwise forces TCP retransmission even
                // when the forwarder still has capacity. Keep admission bounded
                // separately by the existing per-task semaphore.
                rustix::net::listen(&socket, MAX_FORWARDS as i32)?;
                socket.set_nonblocking(true)?;
                entry.insert(Listener::Tcp(socket))
            }
        }
        std::collections::hash_map::Entry::Occupied(entry) => {
            let socket = entry.into_mut();
            if matches!(socket, Listener::Tcp(_)) != protocol.is_tcp()
                || socket.local_addr()?.ip() != ip
                || (port != 0 && socket.local_addr()?.port() != port)
            {
                return Err(io::Error::other("Conflicting listener lease"));
            }
            socket
        }
    };
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut buffer = SendAncillaryBuffer::new(&mut space);
    let fds = [socket.as_fd()];
    if !buffer.push(SendAncillaryMessage::ScmRights(&fds)) {
        return Err(io::Error::other("listener descriptor buffer"));
    }
    retry_on_intr(|| {
        sendmsg(
            stream,
            &[IoSlice::new(b"L")],
            &mut buffer,
            SendFlags::NOSIGNAL,
        )
    })?;
    Ok(())
}

// v0, operation, task digest, slot and requested port, optional ULA.
const FRAME: usize = 54;

pub(super) async fn broker(listener: tokio::net::UnixListener) -> io::Result<()> {
    let uid = rustix::process::geteuid().as_raw();
    // Retain the original file descriptions across a supervisor crash. The
    // kernel keeps pending connections queued until the new accept loop runs.
    let mut bank = Reservations::new();
    loop {
        let (mut request, _) = listener.accept().await?;
        let mut frame = [0; FRAME];
        if !request.peer_cred().is_ok_and(|cred| cred.uid() == uid)
            || !matches!(
                tokio::time::timeout(TIMEOUT, request.read_exact(&mut frame)).await,
                Ok(Ok(_))
            )
            || frame[0] != 0
        {
            continue;
        }
        let mut id = [0; 32];
        id.copy_from_slice(&frame[2..34]);
        match frame[1] {
            b'B' | b'P' | b'U' => {
                let peer = (frame[1] == b'P')
                    .then(|| Ipv6Addr::from(<[u8; 16]>::try_from(&frame[38..]).unwrap()));
                let port = u16::from_be_bytes([frame[36], frame[37]]);
                let slot = u16::from_be_bytes([frame[34], frame[35]]);
                let protocol = if frame[1] == b'U' {
                    PortProtocol::Udp
                } else {
                    PortProtocol::Tcp
                };
                if let Err(e) = send(
                    &request,
                    bank.entry(id).or_default(),
                    protocol,
                    slot,
                    port,
                    peer,
                ) {
                    tracing::warn!(port, error = %e, "Cannot reserve listener");
                }
            }
            b'R' => {
                bank.remove(&id);
                let _ = request.write_all(b"R").await;
            }
            _ => continue,
        }
    }
}

fn request(
    path: &Path,
    id: &str,
    op: u8,
    slot: u16,
    port: u16,
    peer: Option<Ipv6Addr>,
) -> io::Result<UnixStream> {
    let mut frame = [0; FRAME];
    frame[1] = op;
    hex::decode_to_slice(id, &mut frame[2..34]).map_err(io::Error::other)?;
    frame[34..36].copy_from_slice(&slot.to_be_bytes());
    frame[36..38].copy_from_slice(&port.to_be_bytes());
    if let Some(ip) = peer {
        frame[38..].copy_from_slice(&ip.octets());
    }
    let mut stream = UnixStream::connect(path.join(SOCKET))?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.write_all(&frame)?;
    Ok(stream)
}

pub(super) fn release(path: &Path, id: &str) -> io::Result<()> {
    let mut stream = request(path, id, b'R', 0, 0, None)?;
    let mut reply = [0];
    stream.read_exact(&mut reply)?;
    if reply != *b"R" {
        return Err(io::Error::other("Listener release not acknowledged"));
    }
    Ok(())
}

#[cfg(test)]
fn reserve(path: &Path, id: &str, slot: u16, port: u16) -> io::Result<TcpListener> {
    match reserve_at(path, id, slot, port, None, PortProtocol::Tcp)? {
        Listener::Tcp(socket) => Ok(socket),
        Listener::Udp(_) => unreachable!(),
    }
}

pub(super) fn reserve_at(
    path: &Path,
    id: &str,
    slot: u16,
    port: u16,
    peer: Option<Ipv6Addr>,
    protocol: PortProtocol,
) -> io::Result<Listener> {
    let ip = listener_ip(peer, port)?;
    let op = match (protocol, peer) {
        (PortProtocol::Tcp, None) => b'B',
        (PortProtocol::Tcp, Some(_)) => b'P',
        (PortProtocol::Udp, None) => b'U',
        (PortProtocol::Udp, Some(_)) => return Err(io::Error::other("UDP requires loopback")),
    };
    let stream = request(path, id, op, slot, port, peer)?;
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut buffer = RecvAncillaryBuffer::new(&mut space);
    let mut reply = [0];
    // A child can exit during the timed receive. Retry the interrupted
    // syscall on the same socket without replaying the reservation.
    retry_on_intr(|| {
        recvmsg(
            &stream,
            &mut [IoSliceMut::new(&mut reply)],
            &mut buffer,
            RecvFlags::CMSG_CLOEXEC,
        )
    })?;
    let fd = buffer
        .drain()
        .find_map(|msg| match msg {
            RecvAncillaryMessage::ScmRights(mut fds) => fds.next(),
            _ => None,
        })
        .ok_or_else(|| io::Error::other(format!("listener {port} unavailable")))?;
    use rustix::net::{SocketType, sockopt::socket_type};
    let socket = match (protocol, socket_type(&fd)?) {
        (PortProtocol::Tcp, SocketType::STREAM) => Listener::Tcp(TcpListener::from(fd)),
        (PortProtocol::Udp, SocketType::DGRAM) => Listener::Udp(UdpSocket::from(fd)),
        _ => return Err(io::Error::other("unexpected listener protocol")),
    };
    let addr = socket.local_addr()?;
    if reply != *b"L" || addr.ip() != ip || (port != 0 && port != addr.port()) {
        return Err(io::Error::other("unexpected listener address"));
    }
    Ok(socket)
}

pub(super) type Route = (Listener, SocketAddrV4);

// Each source address gets a connected upstream socket. Keep datagram
// boundaries and never send a reply to a different local client.
async fn udp_peer(
    listener: Arc<tokio::net::UdpSocket>,
    client: SocketAddr,
    target: SocketAddrV4,
    mut incoming: mpsc::Receiver<Vec<u8>>,
) -> io::Result<()> {
    let upstream = tokio::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
    upstream.connect(target).await?;
    let mut packet = vec![0; MAX_DATAGRAM];
    loop {
        tokio::select! {
            data = incoming.recv() => {
                let Some(data) = data else {return Ok(())};
                upstream.send(&data).await?;
            }
            received = upstream.recv(&mut packet) => {
                listener.send_to(&packet[..received?],client).await?;
            }
            _ = tokio::time::sleep(UDP_IDLE) => return Ok(()),
        }
    }
}

async fn forward_udp(
    listener: tokio::net::UdpSocket,
    target: SocketAddrV4,
    permits: Arc<Semaphore>,
) {
    let listener = Arc::new(listener);
    let mut packet = vec![0; MAX_DATAGRAM];
    let mut active = JoinSet::new();
    let mut clients = HashMap::new();
    loop {
        tokio::select! {
            Some(Ok(client)) = active.join_next(), if !active.is_empty() => {
                clients.remove(&client);
            }
            received = listener.recv_from(&mut packet) => {
                let Ok((len,client)) = received else {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                };
                let sender = match clients.entry(client) {
                    std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        let Ok(permit) = permits.clone().try_acquire_owned() else {continue};
                        let (tx,rx) = mpsc::channel(2);
                        let socket = listener.clone();
                        active.spawn(async move {
                            let _permit = permit;
                            let _ = udp_peer(socket, client, target, rx).await;
                            client
                        });
                        entry.insert(tx)
                    }
                };
                // A saturated flow drops packets rather than blocking other senders.
                let _ = sender.try_send(packet[..len].to_vec());
            }
        }
    }
}

/// Dropping the task's JoinSet cancels the listener and all copies before an
/// address can be reused. Existing requests drain at the proxy before removal.
pub(super) fn forward(routes: Vec<Route>) -> io::Result<JoinSet<()>> {
    let mut listeners = JoinSet::new();
    let permits = Arc::new(Semaphore::new(MAX_FORWARDS));
    let datagrams = Arc::new(Semaphore::new(MAX_UDP_PEERS));
    for (listener, target) in routes {
        let listener = match listener {
            Listener::Udp(socket) => {
                listeners.spawn(forward_udp(
                    tokio::net::UdpSocket::from_std(socket)?,
                    target,
                    datagrams.clone(),
                ));
                continue;
            }
            Listener::Tcp(socket) => tokio::net::TcpListener::from_std(socket)?,
        };
        let permits = permits.clone();
        listeners.spawn(async move {
            let mut active = JoinSet::new();
            loop {
                tokio::select! {
                    Some(_) = active.join_next(), if !active.is_empty() => {},
                    accepted = listener.accept() => {
                        let Ok((mut incoming, _)) = accepted else {
                            tokio::time::sleep(Duration::from_millis(50)).await;
                            continue;
                        };
                        let Ok(permit) = permits.clone().try_acquire_owned() else {
                            continue;
                        };
                        active.spawn(async move {
                            let _permit = permit;
                            let connect = tokio::net::TcpStream::connect(target);
                            let Ok(Ok(mut upstream)) = tokio::time::timeout(TIMEOUT, connect).await else {
                                return;
                            };
                            let _ = incoming.set_nodelay(true);
                            let _ = upstream.set_nodelay(true);
                            let _ = tokio::io::copy_bidirectional_with_sizes(
                                &mut incoming,
                                &mut upstream,
                                256 * 1024,
                                256 * 1024,
                            )
                            .await;
                        });
                    }
                }
            }
        });
    }
    Ok(listeners)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn broker_hands_off_only_loopback_and_forwards_half_close() {
        use tokio::{
            io::AsyncWriteExt,
            net::{TcpStream, UnixListener},
        };
        let directory = tempfile::tempdir().unwrap();
        let socket = UnixListener::bind(directory.path().join(SOCKET)).unwrap();
        let job = tokio::spawn(broker(socket));
        let task = "a".repeat(64);
        let client = reserve(directory.path(), &task, 0, 0).unwrap();
        let port = client.local_addr().unwrap().port();
        assert!(reserve(directory.path(), &"b".repeat(64), 0, port).is_err());
        assert!(reserve(directory.path(), &task, 1, 80).is_err());
        let peer = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = SocketAddrV4::new(Ipv4Addr::LOCALHOST, peer.local_addr().unwrap().port());
        let mut listeners = forward(vec![(Listener::Tcp(client), target)]).unwrap();
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();
        stream.write_all(b"hello").await.unwrap();
        stream.shutdown().await.unwrap();
        let (mut server, _) = peer.accept().await.unwrap();
        let mut data = Vec::new();
        server.read_to_end(&mut data).await.unwrap();
        assert_eq!(data, b"hello");
        server.write_all(b"world").await.unwrap();
        let mut response = [0; 5];
        stream.read_exact(&mut response).await.unwrap();
        assert_eq!(&response, b"world");
        listeners.shutdown().await;
        job.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn udp_leases_and_client_flows_are_independent_and_loopback_only() {
        let _fds = crate::TEST_FDS.read().await;
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let server = tokio::net::UnixListener::bind(root.join(SOCKET)).unwrap();
        let job = tokio::spawn(broker(server));
        let task = "f".repeat(64);
        let udp = |slot, port| reserve_at(root, &task, slot, port, None, PortProtocol::Udp);
        let original = udp(0, 0).unwrap();
        let addr = original.local_addr().unwrap();
        assert!(addr.ip().is_loopback());
        assert!(udp(1, addr.port()).is_err());
        assert!(udp(2, 53).is_err());
        assert!(reserve(root, &task, 0, addr.port()).is_err());
        drop(original);
        let listener = udp(0, addr.port()).unwrap();
        let upstream = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let target = SocketAddrV4::new(Ipv4Addr::LOCALHOST, upstream.local_addr().unwrap().port());
        let mut forwarders = forward(vec![(listener, target)]).unwrap();
        tokio::time::timeout(TIMEOUT, async {
            let mut senders = Vec::new();
            for payload in [b"a".as_slice(), b"two", b""] {
                let client = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
                client.send_to(payload, addr).await.unwrap();
                let mut buf = [0; 8];
                let (len, source) = upstream.recv_from(&mut buf).await.unwrap();
                assert_eq!(&buf[..len], payload);
                senders.push((client, source, payload));
            }
            for (client, source, payload) in senders.into_iter().rev() {
                upstream.send_to(payload, source).await.unwrap();
                let mut buf = [0; 8];
                let (len, reply) = client.recv_from(&mut buf).await.unwrap();
                assert_eq!(reply, addr);
                assert_eq!(&buf[..len], payload);
            }
        })
        .await
        .unwrap();
        forwarders.shutdown().await;
        release(root, &task).unwrap();
        job.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn published_listener_queues_a_wake_burst_before_accept() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let socket = tokio::net::UnixListener::bind(root.join(SOCKET)).unwrap();
        let job = tokio::spawn(broker(socket));
        let task = "d".repeat(64);
        let listener = reserve(root, &task, 0, 0).unwrap();
        let address = listener.local_addr().unwrap();
        // Exceed the standard listener's default backlog while keeping
        // descriptor use modest on small runners. Linux caps listen() at
        // somaxconn, including in network namespaces with lower limits.
        let limit = std::fs::read_to_string("/proc/sys/net/core/somaxconn")
            .unwrap()
            .trim()
            .parse::<usize>()
            .unwrap()
            .min(256);
        let mut pending = Vec::new();
        tokio::time::timeout(TIMEOUT, async {
            for _ in 0..limit {
                pending.push(tokio::net::TcpStream::connect(address).await.unwrap());
            }
        })
        .await
        .expect("published listener dropped queued connections");
        drop(pending);
        drop(listener);
        release(root, &task).unwrap();
        job.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reservation_survives_runtime_exit_with_queued_connection() {
        let _fds = crate::TEST_FDS.write().await;
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let socket = tokio::net::UnixListener::bind(root.join(SOCKET)).unwrap();
        let job = tokio::spawn(broker(socket));
        let task = "c".repeat(64);
        let first = reserve(root, &task, 0, 0).unwrap();
        let address = first.local_addr().unwrap();
        drop(first);
        assert!(TcpListener::bind(address).is_err());
        let pending = tokio::net::TcpStream::connect(address).await.unwrap();
        let recovered = reserve(root, &task, 0, address.port()).unwrap();
        assert_eq!(recovered.local_addr().unwrap(), address);
        let (accepted, peer) = recovered.accept().unwrap();
        assert_eq!(peer, pending.local_addr().unwrap());
        drop((accepted, pending, recovered));
        release(root, &task).unwrap();
        release(root, &task).unwrap();
        assert!(reserve(root, &"d".repeat(64), 0, address.port()).is_ok());
        job.abort();
    }
}

#[test]
fn private_listeners_require_explicit_matching_ports_and_private_addresses() {
    let private = "fd00::1".parse().unwrap();
    assert!(!PeerPorts::parse("").unwrap().allows(private, 1024, 1024));
    for bad in [
        "0",
        "1023",
        "65536",
        "1024,",
        "1024,1024",
        "+1024",
        " 1024",
        "*",
    ] {
        assert!(PeerPorts::parse(bad).is_err(), "{bad}");
    }
    let policy = PeerPorts::parse("1024,23456,65535").unwrap();
    for port in [1024, 23456, 65535] {
        assert!(policy.allows(private, port, port));
    }
    assert!(!policy.allows(private, 1024, 23456));
    assert!(!policy.allows(private, 0, 0));
    assert!(!policy.allows(private, 8888, 8888));
    for ip in ["::", "::1", "::ffff:127.0.0.1", "2001:db8::1", "fe80::1"] {
        assert!(!policy.allows(ip.parse().unwrap(), 1024, 1024));
    }
    assert_eq!(
        listener_ip(None, 1024).unwrap(),
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    );
}
