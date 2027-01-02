//! Private task networks. Only the service account talks to the host-side
//! listener broker. The runtime and Netavark run inside the owner namespaces.
use serde::{Deserialize, Serialize};
use std::net::Ipv4Addr;
mod routes;
pub use routes::{Route, RouteTable};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct NetworkSpec {
    pub networks: Vec<Network>,
    pub ports: Vec<PublishedPort>,
    pub dns: Vec<String>,
    pub dns_search: Vec<String>,
    pub dns_options: Vec<String>,
    pub extra_hosts: Vec<String>,
    pub hostname: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Network {
    pub name: String,
    pub aliases: Vec<String>,
    pub internal: bool,
    pub ipv6: bool,
    pub dns: bool,
    pub native_id: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PublishedPort {
    #[serde(default, skip_serializing_if = "PortProtocol::is_tcp")]
    pub protocol: PortProtocol,
    pub peer_address: Option<std::net::Ipv6Addr>,
    /// Zero requests an ephemeral host port.
    pub host: u16,
    pub target: u16,
}

impl PublishedPort {
    /// Publish a loopback port. A zero host port requests an ephemeral port.
    pub fn new(protocol: PortProtocol, host: u16, target: u16) -> Self {
        Self {
            protocol,
            host,
            target,
            peer_address: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PortProtocol {
    #[default]
    Tcp,
    Udp,
}

impl PortProtocol {
    pub fn is_tcp(&self) -> bool {
        *self == Self::Tcp
    }
}

fn validate_native_id(id: &str) -> Result<(), String> {
    if id.len() != 32 || !id.bytes().all(|b| matches!(b,b'0'..=b'9' | b'a'..=b'f')) {
        return Err("native network ID must be 32 lowercase hex characters".into());
    }
    Ok(())
}

/// Host and runtime must agree on this address even before any task exists.
pub fn native_gateway(id: &str) -> Result<Ipv4Addr, String> {
    validate_native_id(id)?;
    let bytes = hex::decode(id).map_err(|e| e.to_string())?;
    let octet = 64 + bytes[6] % 32;
    let octet = if octet >= 88 { octet - 32 } else { octet };
    Ok(Ipv4Addr::new(10, octet, bytes[7], 1))
}

/// Bridge interface in the network owner's namespace.
pub fn native_bridge_name(id: &str) -> Result<String, String> {
    validate_native_id(id)?;
    Ok(format!("tks{}", &id[..12]))
}

/// Abstract Unix datagram socket name the private gateway relay must bind.
pub fn native_relay_name(id: &str) -> Result<String, String> {
    validate_native_id(id)?;
    Ok(format!("roka-private-{id}"))
}

#[cfg(target_os = "linux")]
mod direct;
#[cfg(target_os = "linux")]
mod manager;
#[cfg(target_os = "linux")]
mod owner;
#[cfg(target_os = "linux")]
mod plan;
#[cfg(target_os = "linux")]
mod ports;
#[cfg(target_os = "linux")]
pub use manager::{NetworkManager, check_bridge_helpers};
#[cfg(target_os = "linux")]
pub use owner::serve_owner;
#[cfg(target_os = "linux")]
pub use plan::NetworkState;
#[cfg(target_os = "linux")]
pub(crate) use plan::validate_networks;
#[cfg(target_os = "linux")]
pub(crate) use ports::PeerPorts;
