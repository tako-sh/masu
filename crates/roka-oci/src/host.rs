//! Opt-in access from a private VM to specific host loopback ports.
//! Each TCP connection or UDP peer gets its own stream on a trusted transport.
//! Dropping the forwarding future revokes the listener and all connections.
use crate::network::PortProtocol;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    io::{self, Error},
    net::{Ipv4Addr, SocketAddr},
    num::NonZeroU16,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional},
    net::{TcpListener, TcpStream, UdpSocket, UnixStream},
    sync::{mpsc, oneshot},
    task::JoinSet,
    time::timeout,
};

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct HostPort {
    pub port: NonZeroU16,
    pub protocol: PortProtocol,
}

impl std::str::FromStr for HostPort {
    type Err = &'static str;
    fn from_str(input: &str) -> Result<Self, Self::Err> {
        let (port, protocol) = input.split_once('/').unwrap_or((input, "tcp"));
        let protocol = match protocol {
            "tcp" => PortProtocol::Tcp,
            "udp" => PortProtocol::Udp,
            _ => return Err("expected PORT[/tcp|/udp]"),
        };
        Ok(Self {
            port: port.parse().map_err(|_| "expected port from 1 to 65535")?,
            protocol,
        })
    }
}

/// Send only over an authenticated host-to-guest channel.
#[derive(Serialize, Deserialize)]
pub enum HostRequest {
    Listen(HostPort),
    Connect(u64),
}

const LIMIT: usize = 64;
const IDLE: Duration = Duration::from_secs(60);

impl HostPort {
    /// Open one control stream and a fresh data stream per connection. The
    /// second tuple member keeps transport-specific resources alive.
    pub async fn forward<L: Send + 'static, F: Future<Output = io::Result<(UnixStream, L)>>>(
        self,
        open: impl Fn(HostRequest) -> F,
        ready: impl FnOnce(),
    ) -> io::Result<()> {
        let (mut control, _lease) = open(HostRequest::Listen(self)).await?;
        let mut message = vec![0; control.read_u16().await? as usize];
        if !message.is_empty() {
            control.read_exact(&mut message).await?;
            return Err(Error::other(String::from_utf8_lossy(&message).into_owned()));
        }
        ready();
        let mut clients = JoinSet::new();
        loop {
            let id = control.read_u64().await?;
            while clients.try_join_next().is_some() {}
            if clients.len() >= LIMIT {
                return Err(Error::other("host port connection limit reached"));
            }
            let (mut stream, lease) = open(HostRequest::Connect(id)).await?;
            clients.spawn(async move {
                let _lease = lease;
                let addr = (Ipv4Addr::LOCALHOST, self.port.get());
                if self.protocol.is_tcp() {
                    let mut local = TcpStream::connect(addr).await?;
                    copy_bidirectional(&mut stream, &mut local).await?;
                } else {
                    let local = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
                    local.connect(addr).await?;
                    let (mut read, mut write) = stream.split();
                    let outbound = async {
                        loop {
                            local.send(&read_packet(&mut read).await?).await?;
                        }
                    };
                    let inbound = async {
                        let mut buf = vec![0; 65536];
                        loop {
                            let n = local.recv(&mut buf).await?;
                            write_packet(&mut write, &buf[..n]).await?;
                        }
                    };
                    let result: io::Result<()> = tokio::select! {r=outbound=>r,r=inbound=>r};
                    result?;
                }
                Ok::<_, io::Error>(())
            });
        }
    }
}

async fn read_packet(stream: &mut (impl AsyncReadExt + Unpin)) -> io::Result<Vec<u8>> {
    let mut buf = vec![0; stream.read_u16().await? as usize];
    stream.read_exact(&mut buf).await?;
    Ok(buf)
}
async fn write_packet(stream: &mut (impl AsyncWriteExt + Unpin), data: &[u8]) -> io::Result<()> {
    stream.write_u16(data.len() as u16).await?;
    stream.write_all(data).await
}

/// One instance per guest. Bind only to the guest's private, local gateway.
#[derive(Default)]
pub struct HostAccess {
    next: AtomicU64,
    pending: Mutex<HashMap<u64, oneshot::Sender<UnixStream>>>,
}

impl HostAccess {
    pub async fn serve(
        &self,
        address: Ipv4Addr,
        request: HostRequest,
        mut control: UnixStream,
    ) -> io::Result<()> {
        let port = match request {
            HostRequest::Connect(id) => {
                return self
                    .pending
                    .lock()
                    .unwrap()
                    .remove(&id)
                    .ok_or_else(|| Error::other("expired host connection"))?
                    .send(control)
                    .map_err(|_| Error::other("host connection closed"));
            }
            HostRequest::Listen(port) => port,
        };
        let addr = (address, port.port.get());
        let listener = if port.protocol.is_tcp() {
            TcpListener::bind(addr).await.map(Listener::Tcp)
        } else {
            UdpSocket::bind(addr)
                .await
                .map(|s| Listener::Udp(Arc::new(s), HashMap::new()))
        };
        let mut listener = match listener {
            Ok(listener) => listener,
            Err(e) => return write_packet(&mut control, e.to_string().as_bytes()).await,
        };
        control.write_u16(0).await?;
        let mut clients = JoinSet::new();
        loop {
            let flow = tokio::select! {
                _=control.read_u8()=>return Ok(()),
                Some(_)=clients.join_next()=>continue,
                flow=listener.accept()=>flow?,
            };
            if clients.len() >= LIMIT {
                continue;
            }
            let id = self.next.fetch_add(1, Ordering::Relaxed);
            let (tx, rx) = oneshot::channel();
            self.pending.lock().unwrap().insert(id, tx);
            let result = timeout(Duration::from_secs(5), async {
                control.write_u64(id).await?;
                tokio::select! {
                    stream=rx=>stream.map_err(Error::other),
                    _=control.read_u8()=>Err(Error::other("host disconnected")),
                }
            })
            .await;
            self.pending.lock().unwrap().remove(&id);
            clients.spawn(flow.relay(result??));
        }
    }
}

type Peers = HashMap<SocketAddr, mpsc::Sender<Vec<u8>>>;
enum Listener {
    Tcp(TcpListener),
    Udp(Arc<UdpSocket>, Peers),
}
enum Flow {
    Tcp(TcpStream),
    Udp(Arc<UdpSocket>, SocketAddr, mpsc::Receiver<Vec<u8>>),
}

impl Listener {
    async fn accept(&mut self) -> io::Result<Flow> {
        let Self::Udp(socket, peers) = self else {
            let Self::Tcp(listener) = self else {
                unreachable!()
            };
            return Ok(Flow::Tcp(listener.accept().await?.0));
        };
        let mut buf = vec![0; 65536];
        loop {
            let (size, peer) = socket.recv_from(&mut buf).await?;
            peers.retain(|_, tx| !tx.is_closed());
            if let Some(tx) = peers.get(&peer) {
                let _ = tx.try_send(buf[..size].to_vec());
                continue;
            }
            let (tx, rx) = mpsc::channel(16);
            buf.truncate(size);
            tx.try_send(buf).unwrap();
            peers.insert(peer, tx);
            return Ok(Flow::Udp(socket.clone(), peer, rx));
        }
    }
}
impl Flow {
    async fn relay(self, mut stream: UnixStream) -> io::Result<()> {
        match self {
            Self::Tcp(mut tcp) => {
                copy_bidirectional(&mut tcp, &mut stream).await?;
            }
            Self::Udp(socket, peer, mut rx) => {
                let (mut read, mut write) = stream.split();
                let outbound = async {
                    while let Some(packet) = timeout(IDLE, rx.recv()).await? {
                        write_packet(&mut write, &packet).await?;
                    }
                    Ok(())
                };
                let inbound = async {
                    loop {
                        socket.send_to(&read_packet(&mut read).await?, peer).await?;
                    }
                };
                let result: io::Result<()> = tokio::select! {r=outbound=>r,r=inbound=>r};
                result?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const GUEST: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 2);
    async fn start(port: u16, protocol: PortProtocol) -> tokio::task::JoinHandle<io::Result<()>> {
        let access = Arc::new(HostAccess::default());
        let (tx, rx) = oneshot::channel();
        let port = HostPort {
            port: port.try_into().unwrap(),
            protocol,
        };
        let handle = tokio::spawn(port.forward(
            move |request| {
                let guest = access.clone();
                async move {
                    let (a, b) = UnixStream::pair()?;
                    tokio::spawn(async move { guest.serve(GUEST, request, b).await });
                    Ok((a, ()))
                }
            },
            move || {
                tx.send(()).unwrap();
            },
        ));
        rx.await.unwrap();
        handle
    }

    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn tcp_is_concurrent_and_revoked_on_disconnect() -> io::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let grant = start(port, PortProtocol::Tcp).await;
        let mut first = TcpStream::connect((GUEST, port)).await?;
        let (mut host, _) = listener.accept().await?;
        let mut second = TcpStream::connect((GUEST, port)).await?;
        let (mut other, _) = listener.accept().await?;
        second.write_all(b"hi").await?;
        second.shutdown().await?;
        assert_eq!(other.read_u16().await?, u16::from_be_bytes(*b"hi"));
        other.write_all(b"ok").await?;
        assert_eq!(second.read_u16().await?, u16::from_be_bytes(*b"ok"));
        grant.abort();
        assert_eq!(
            timeout(Duration::from_secs(2), first.read(&mut [0])).await??,
            0
        );
        assert_eq!(host.read(&mut [0]).await?, 0);
        assert!(TcpStream::connect((GUEST, port)).await.is_err());
        Ok(())
    }

    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn udp_preserves_peers_and_datagram_boundaries() -> io::Result<()> {
        let host = UdpSocket::bind("127.0.0.1:0").await?;
        let port = host.local_addr()?.port();
        let grant = start(port, PortProtocol::Udp).await;
        let a = UdpSocket::bind((GUEST, 0)).await?;
        let b = UdpSocket::bind((GUEST, 0)).await?;
        let mut buf = [0; 16];
        let mut peers = vec![];
        for (socket, packet) in [(&a, &b"one"[..]), (&b, &b""[..]), (&a, &b"two"[..])] {
            socket.send_to(packet, (GUEST, port)).await?;
            let (n, peer) = timeout(Duration::from_secs(2), host.recv_from(&mut buf)).await??;
            assert_eq!(&buf[..n], packet);
            peers.push(peer);
            host.send_to(b"reply", peer).await?;
            assert_eq!(
                timeout(Duration::from_secs(2), socket.recv(&mut buf)).await??,
                5
            );
        }
        assert_ne!(peers[0], peers[1]);
        assert_eq!(peers[0], peers[2]);
        grant.abort();
        Ok(())
    }
    #[test]
    fn explicit_ports_only() {
        for input in ["0", "80/icmp", "127.0.0.1:80", "65536", "*"] {
            assert!(input.parse::<HostPort>().is_err());
        }
        assert!("80".parse::<HostPort>().unwrap().protocol.is_tcp());
        assert!(!"53/udp".parse::<HostPort>().unwrap().protocol.is_tcp());
    }
}
