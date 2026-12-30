//! Standalone containers use a routed /30 and a private veth pair. No
//! per-container bridge, DNS registration, or mutable firewall rules.
use futures_util::TryStreamExt;
use rtnetlink::{
    Handle, LinkUnspec, LinkVeth, RouteMessageBuilder,
    packet_route::link::{InfoData, InfoVeth},
};
use rustix::thread::{UnshareFlags, unshare_unsafe};
use std::{
    fs::{self, File},
    io::{self, Error},
    net::Ipv4Addr,
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::Path,
    process::Command,
    time::Duration,
};

// Installed atomically after verifying the runtime's private owner namespace.
// Never permit routing between standalone links or to/from a project bridge.
// Only replies to locally initiated connections (e.g. a published port) may
// enter the owner. The slirp DNS stub lives behind tap0.
const POLICY: &str = r#"
add table inet roka_direct
delete table inet roka_direct
table inet roka_direct {
    chain input {
        type filter hook input priority -10; policy accept;
        iifname "msv*" fib saddr . iif oif missing drop
        iifname "msv*" ct state != { established, related } drop
    }
    chain forward {
        type filter hook forward priority -10; policy accept;
        iifname "msv*" fib saddr . iif oif missing drop
        iifname "msv*" oifname != "tap0" drop
        oifname "msv*" iifname != "tap0" drop
        oifname "msv*" ct state != { established, related } drop
    }
    chain nat {
        type nat hook postrouting priority srcnat; policy accept;
        oifname "tap0" ip saddr 10.96.0.0/11 masquerade
    }
}
"#;

pub(super) fn initialize() -> Result<(), String> {
    let output = Command::new("nft")
        .arg(POLICY)
        .env_remove("NOTIFY_SOCKET")
        .output()
        .map_err(|e| format!("installing standalone network policy: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "standalone network policy: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    let forwarding = "/proc/sys/net/ipv4/ip_forward";
    if fs::read_to_string(forwarding)
        .map_err(|e| e.to_string())?
        .trim()
        != "1"
    {
        fs::write(forwarding, "1").map_err(|e| format!("enabling private IPv4 routing: {e}"))?;
    }
    Ok(())
}

fn connect() -> io::Result<Handle> {
    let (connection, handle, _) = rtnetlink::new_connection()?;
    tokio::spawn(connection);
    Ok(handle)
}

async fn index(handle: &Handle, name: &str) -> io::Result<u32> {
    match handle
        .link()
        .get()
        .match_name(name)
        .execute()
        .try_next()
        .await
    {
        Ok(Some(link)) => Ok(link.header.index),
        Ok(None) => Err(Error::from_raw_os_error(libc::ENODEV)),
        Err(rtnetlink::Error::NetlinkError(e)) => Err(e.to_io()),
        Err(e) => Err(Error::other(e)),
    }
}

async fn address(handle: &Handle, name: &str, ip: Ipv4Addr) -> io::Result<u32> {
    let idx = index(handle, name).await?;
    handle
        .address()
        .add(idx, ip.into(), 30)
        .execute()
        .await
        .map_err(Error::other)?;
    handle
        .link()
        .set(LinkUnspec::new_with_index(idx).up().build())
        .execute()
        .await
        .map_err(Error::other)?;
    Ok(idx)
}

pub(super) fn valid(ip: Ipv4Addr) -> bool {
    (u32::from(ip) & 0xffe0_0003) == 0x0a60_0002
}

fn interface(ip: Ipv4Addr) -> String {
    format!("msv{:08x}", u32::from(ip))
}

async fn create(path: &Path, ip: Ipv4Addr) -> io::Result<()> {
    let name = interface(ip);
    let owner = File::open("/proc/thread-self/ns/net")?;
    // Netlink sockets stay bound to their original network namespace.
    let host = connect()?;
    // SAFETY: this single-use OS thread runs its own current-thread executor,
    // never serves another task and exits without rejoining the owner.
    unsafe { unshare_unsafe(UnshareFlags::NEWNET)? };
    let current = "/proc/thread-self/ns/net";
    rustix::mount::mount_bind(current, path)?;
    let pinned = fs::metadata(path)?;
    let fresh = fs::metadata(current)?;
    if (fresh.dev(), fresh.ino()) != (pinned.dev(), pinned.ino())
        || fresh.ino() == owner.metadata()?.ino()
    {
        return Err(Error::other("network namespace was not pinned"));
    }
    let task = connect()?;
    let peer = LinkUnspec::new_with_name(&name)
        .setns_by_fd(owner.as_raw_fd())
        .build();
    let veth = LinkVeth::new("eth0", &name)
        .set_info_data(InfoData::Veth(InfoVeth::Peer(peer)))
        .build();
    task.link()
        .add(veth)
        .execute()
        .await
        .map_err(Error::other)?;
    let gateway = Ipv4Addr::from(u32::from(ip) - 1);
    address(&host, &name, gateway).await?;
    let idx = address(&task, "eth0", ip).await?;
    let lo = index(&task, "lo").await?;
    task.link()
        .set(LinkUnspec::new_with_index(lo).up().build())
        .execute()
        .await
        .map_err(Error::other)?;
    let default = RouteMessageBuilder::<Ipv4Addr>::new()
        .gateway(gateway)
        .output_interface(idx)
        .build();
    task.route()
        .add(default)
        .execute()
        .await
        .map_err(Error::other)
}

// The kernel releases a veth pair when the last reference to the task
// namespace goes away. That can lag behind unmount, e.g. during diagnostics.
// The owner-side name is derived from the IP and survives supervisor restart.
pub(super) fn peer_index(ip: Ipv4Addr) -> io::Result<Option<u32>> {
    use rustix::net::{AddressFamily, SocketFlags, SocketType, netdevice, socket_with};
    let socket = socket_with(
        AddressFamily::INET,
        SocketType::DGRAM,
        SocketFlags::CLOEXEC,
        None,
    )?;
    match netdevice::name_to_index(&socket, &interface(ip)) {
        Ok(index) => Ok(Some(index)),
        Err(rustix::io::Errno::NODEV) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

// Disconnect synchronously before unpinning. Explicit RTM_DELLINK waits
// for kernel grace periods even when nothing still uses the namespace.
pub(super) fn disconnect(ip: Ipv4Addr) -> io::Result<()> {
    let Some(idx) = peer_index(ip)? else {
        return Ok(());
    };
    tokio::runtime::Handle::current().block_on(async {
        tokio::time::timeout(
            Duration::from_secs(10),
            connect()?
                .link()
                .set(LinkUnspec::new_with_index(idx).down().build())
                .execute(),
        )
        .await?
        .map_err(Error::other)
    })
}

pub(super) fn setup(ip: Ipv4Addr, path: &Path) -> Result<(), String> {
    // Never unshare on a recycled Tokio worker.
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("roka-link".into())
            .spawn_scoped(scope, || {
                let executor = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?;
                executor.block_on(async {
                    tokio::time::timeout(Duration::from_secs(10), create(path, ip)).await?
                })
            })?
            .join()
            .map_err(|_| Error::other("network worker failed"))?
    })
    .map_err(|e: io::Error| format!("standalone link {ip}: {e}"))
}
