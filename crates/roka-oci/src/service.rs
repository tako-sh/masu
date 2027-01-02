//! The private create request is shared by all clients. The Linux daemon
//! validates it independently before resolving images or touching the host.
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Docker/Compose durations use Go time units. Bare zero is also valid.
pub fn parse_duration(raw: &str) -> Option<std::time::Duration> {
    if raw == "0" {
        return Some(std::time::Duration::ZERO);
    }
    let value = go_duration::parse_go_duration(raw).ok()?;
    Some(std::time::Duration::from_nanos(
        value.nanoseconds().try_into().ok()?,
    ))
}

#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Program {
    pub entrypoint: Option<Vec<String>>,
    pub command: Vec<String>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Network {
    pub name: String,
    pub aliases: Vec<String>,
    pub internal: bool,
    pub ipv6: bool,
    /// Register aliases and resolve services on this bridge.
    pub dns: bool,
    /// A 32-character lowercase hex identity for a private service gateway.
    pub native_id: Option<String>,
}

impl Network {
    pub fn named(name: String) -> Self {
        Self {
            name,
            aliases: vec![],
            internal: false,
            ipv6: false,
            dns: true,
            native_id: None,
        }
    }

    /// Attach an internal IPv4 gateway alongside a private project network.
    /// The gateway receives DNS queries directly or via the project's resolver.
    pub fn native(name: String, id: String) -> Self {
        Self {
            internal: true,
            dns: false,
            native_id: Some(id),
            ..Self::named(name)
        }
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PublishedPort {
    pub host: Option<u16>,
    pub target: u16,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub enum Mount {
    Bind {
        source: String,
        target: String,
        read_only: bool,
    },
    Volume {
        source: String,
        target: String,
        read_only: bool,
        nocopy: bool,
    },
    Tmpfs {
        noexec: bool,
        uid: Option<u32>,
        gid: Option<u32>,
        target: String,
        read_only: bool,
        size: Option<String>,
        mode: Option<u32>,
    },
}

impl Mount {
    pub fn bind(source: &str, target: &str, read_only: bool) -> Result<Self, String> {
        if !Path::new(source).is_absolute() || source.chars().any(|c| c == ',' || c.is_control()) {
            return Err("Container mount source must be an absolute path without commas or control characters".into());
        }
        Ok(Self::Bind {
            source: source.into(),
            target: target.into(),
            read_only,
        })
    }
}

#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    pub cpus: Option<String>,
    pub memory: Option<String>,
    pub swap: Option<String>,
    pub pids: Option<String>,
    pub nofile: Option<u64>,
    pub cpuset: Option<String>,
    pub cpu_period: Option<String>,
    pub cpu_quota: Option<String>,
    pub cpu_shares: Option<String>,
    pub memory_reservation: Option<String>,
    pub shm_size: Option<String>,
    pub oom_score_adj: Option<String>,
}

#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Health {
    pub disabled: bool,
    pub command: Option<Vec<String>>,
    pub interval: Option<String>,
    pub timeout: Option<String>,
    pub retries: Option<String>,
    pub start_period: Option<String>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Secret {
    pub target: String,
    pub value: String,
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
}

/// An installer creates a private layer. Other roles use the completed layer.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub enum Installation {
    /// Mount a private download cache at the absolute container target.
    /// The cache ID is the scope returned by [`crate::install_scope`].
    Install { cache: String, target: String },
    /// Use a completed job's layer only within its original install scope.
    Prepared { key: String, scope: String },
}

#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct Service {
    pub image: String,
    pub name: Option<String>,
    pub program: Program,
    pub labels: Vec<(String, String)>,
    pub networks: Vec<Network>,
    pub dns: Vec<String>,
    pub dns_options: Vec<String>,
    pub dns_search: Vec<String>,
    pub extra_hosts: Vec<String>,
    pub hostname: Option<String>,
    /// TCP host-to-container publications.
    pub ports: Vec<PublishedPort>,
    /// UDP host-to-container publications on Linux, restricted to IPv4 loopback.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub udp_ports: Vec<PublishedPort>,
    /// Bind a private IPv6 address on ports authorized by both runtime services.
    /// Host and target ports must match. Omit for ordinary loopback forwarding.
    pub peer_address: Option<std::net::Ipv6Addr>,
    /// Required for named volumes. The first underscore in `<project>_<volume>`
    /// separates the project ID from the volume name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume_project: Option<String>,
    pub mounts: Vec<Mount>,
    pub user: Option<String>,
    pub limits: Limits,
    pub umask: Option<u32>,
    pub workdir: Option<String>,
    pub read_only: bool,
    pub cap_drop: Vec<String>,
    pub restart: Option<String>,
    pub stop_signal: Option<String>,
    pub stop_timeout: Option<u64>,
    pub health: Health,
    pub disable_logs: bool,
    pub log_bytes: Option<u64>,
    pub env: Vec<(String, String)>,
    pub secrets: Vec<Secret>,
    pub job: bool,
    pub installation: Option<Installation>,
}

// Never expose application credentials or command arguments to diagnostics.
impl std::fmt::Debug for Service {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Service")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl Service {
    /// Set the container's own Linux hostname. Network DNS aliases are separate.
    pub fn set_hostname(&mut self, hostname: String) -> Result<(), String> {
        // Linux limits the whole UTS name to 64 bytes. Each DNS label must
        // also fit into 63 bytes and begin and end with a letter or digit.
        if hostname.len() > 64
            || hostname.split('.').any(|label| {
                label.is_empty()
                    || label.len() > 63
                    || label.starts_with('-')
                    || label.ends_with('-')
                    || !label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
        {
            return Err("invalid container hostname".into());
        }
        self.hostname = Some(hostname);
        Ok(())
    }

    pub fn new(image: &str, name: Option<&str>) -> Self {
        Self {
            image: image.into(),
            name: name.map(str::to_owned),
            labels: vec![("sh.roka.managed".into(), "true".into())],
            log_bytes: Some(10 * 1024 * 1024),
            ..Self::default()
        }
    }
}
