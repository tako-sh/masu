//! Roka's rootless OCI service and its local control protocol.
//!
//! Use [`client::Instance`] for a particular supervisor or [`client`] for the default one.
//! See [`observe`] for health checks, events and resource usage.
//!
//! ## Routing between hosts
//!
//! The Rust API can attach a standalone service to a local bridge and a controller's
//! private gateway. Compose is optional.
//!
//! ```rust
//! use roka_oci::service::{Network, Service};
//!
//! let mut web = Service::new("example/web", Some("web"));
//! web.networks = vec![
//!     Network::named("apps".into()),
//!     Network::native("services".into(), "00112233445566778899aabbccddeeff".into()),
//! ];
//! ```
//!
//! Use a stable 32-character lowercase hex gateway ID. The controller must run a
//! relay on each host before launch. Use `roka_oci::network::native_relay_name`,
//! `native_bridge_name` and `native_gateway` to locate the socket, bridge and
//! gateway address. Local aliases stay on the named bridge. Its resolver forwards
//! other lookups to the gateway. For `web` to reach `db:5432`, the controller
//! must resolve `db` and route port 5432 to the remote database over a working
//! cross-host connection. A network name alone creates no tunnel.
//!
use std::path::PathBuf;

pub mod bind_events;
pub mod client;
#[cfg(target_os = "linux")]
mod daemon;
pub mod domains;
pub mod host;
pub mod observe;
pub mod probe;
pub mod service;
#[cfg(target_os = "linux")]
pub mod supervision;
#[cfg(target_os = "linux")]
pub use daemon::serve;
#[cfg(target_os = "linux")]
pub mod images;
pub mod namespaces;
// Protocol includes network settings on all client platforms.
pub mod network;
#[cfg(target_os = "linux")]
pub mod spec;
#[cfg(target_os = "linux")]
pub mod task;

pub fn run_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", unsafe { libc::geteuid() })))
        .join("roka-oci")
}

pub fn data_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").expect("runtime requires HOME"))
        .join(".local/share/roka-runtime")
}

/// Derive a stable cache scope from an identity chosen by the caller.
/// Use the same scope for an installer and consumers of its prepared layer.
pub fn install_scope(identity: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(identity.as_bytes()))
}

#[cfg(target_os = "linux")]
fn valid_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

pub fn volume_root() -> PathBuf {
    data_dir().join("volumes")
}

pub mod control;
mod protocol;

// fork inherits sockets and flock leases until exec closes CLOEXEC fds.
// Tests that assert immediate last-close take the write guard. Tests that
// spawn helpers take a shared guard and can still run concurrently.
#[cfg(all(test, target_os = "linux"))]
static TEST_FDS: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());
