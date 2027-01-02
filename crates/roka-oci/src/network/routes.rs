//! Live name and TCP target updates for a controller-owned private gateway.
//! Keep one table per network. The caller supplies its DNS server, listeners,
//! reachable addresses, access controls and cross-host transport.
use std::{
    collections::HashMap,
    io,
    net::{IpAddr, SocketAddr},
    sync::{Arc, RwLock},
};
use tokio::net::TcpStream;

/// A service name can expose multiple ports. Aliases can share the same listener.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Route {
    pub name: String,
    /// The reachable address returned to containers, including the service port.
    pub listen: SocketAddr,
    /// Where the gateway can reach the service over the caller's transport.
    pub target: SocketAddr,
}

#[derive(Default)]
struct Snapshot {
    names: HashMap<String, IpAddr>,
    targets: HashMap<SocketAddr, SocketAddr>,
}

/// Clone to share a network's current routing snapshot across listeners.
#[derive(Clone, Default)]
pub struct RouteTable(Arc<RwLock<Snapshot>>);

fn hostname(name: &str) -> String {
    name.strip_suffix('.').unwrap_or(name).to_ascii_lowercase()
}

impl RouteTable {
    /// Publish a complete replacement atomically. Failed validation leaves the
    /// previous snapshot untouched. Existing connections retain their targets.
    pub fn replace(&self, routes: impl IntoIterator<Item = Route>) -> io::Result<()> {
        let mut next = Snapshot::default();
        for Route {
            name,
            listen,
            target,
        } in routes
        {
            let name = hostname(&name);
            if name.len() > 253
                || name.split('.').any(|part| {
                    part.is_empty()
                        || part.len() > 63
                        || !part
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                })
                || [listen, target]
                    .iter()
                    .any(|a| a.port() == 0 || a.ip().is_unspecified() || a.ip().is_multicast())
                || listen == target
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid gateway route",
                ));
            }
            if next
                .names
                .insert(name, listen.ip())
                .is_some_and(|ip| ip != listen.ip())
                || next
                    .targets
                    .insert(listen, target)
                    .is_some_and(|addr| addr != target)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "conflicting gateway routes",
                ));
            }
        }
        *self.0.write().unwrap() = next;
        Ok(())
    }

    /// Consult this from the gateway resolver. A miss leaves the upstream
    /// decision to the caller. Each table is isolated from other networks.
    pub fn resolve(&self, name: &str) -> Option<IpAddr> {
        self.0.read().unwrap().names.get(&hostname(name)).copied()
    }

    /// Resolve the destination once per accepted connection.
    pub fn target(&self, listen: SocketAddr) -> Option<SocketAddr> {
        self.0.read().unwrap().targets.get(&listen).copied()
    }

    /// Forward a single accepted connection without retaining the routing lock.
    /// A controller can use [Self::target] directly for a custom tunnel.
    pub async fn forward_tcp(&self, mut incoming: TcpStream) -> io::Result<()> {
        let target = self.target(incoming.local_addr()?).ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "no route for this gateway port")
        })?;
        let mut outgoing = TcpStream::connect(target).await?;
        let _ = incoming.set_nodelay(true);
        let _ = outgoing.set_nodelay(true);
        tokio::io::copy_bidirectional_with_sizes(
            &mut incoming,
            &mut outgoing,
            256 * 1024,
            256 * 1024,
        )
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    #[tokio::test]
    async fn updates_are_network_local_atomic_and_do_not_interrupt_open_connections() {
        let gateway = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let first = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let second = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let listen = gateway.local_addr().unwrap();
        let route = |name: &str, peer: &TcpListener| Route {
            name: name.into(),
            listen,
            target: peer.local_addr().unwrap(),
        };
        let table = RouteTable::default();
        table
            .replace([route("db", &first), route("alias", &first)])
            .unwrap();
        assert_eq!(table.resolve("DB."), Some(listen.ip()));
        assert_eq!(RouteTable::default().resolve("db"), None);
        assert!(
            table
                .replace([route("db", &second), route("alias", &first)])
                .is_err()
        );
        assert_eq!(table.target(listen), Some(first.local_addr().unwrap()));
        let mut connections = Vec::new();
        for peer in [&first, &second] {
            let local = TcpStream::connect(listen).await.unwrap();
            let (incoming, _) = gateway.accept().await.unwrap();
            let routes = table.clone();
            let task = tokio::spawn(async move { routes.forward_tcp(incoming).await });
            let (remote, _) =
                tokio::time::timeout(std::time::Duration::from_secs(5), peer.accept())
                    .await
                    .unwrap()
                    .unwrap();
            connections.push((local, remote, task));
            table.replace([route("db", &second)]).unwrap();
            assert_eq!(table.resolve("alias"), None);
        }
        table.replace([]).unwrap();
        assert_eq!(table.resolve("db"), None);
        for (mut local, mut remote, task) in connections {
            remote.write_all(b"ok").await.unwrap();
            let mut reply = [0u8; 2];
            local.read_exact(&mut reply).await.unwrap();
            assert_eq!(&reply, b"ok");
            drop((local, remote));
            task.await.unwrap().unwrap();
        }
    }
}
