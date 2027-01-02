//! Local HTTP routes for published container ports. No LAN access is granted here.
use crate::{client::TaskSummary, probe::HttpProbe};
use std::{
    collections::{BTreeMap, HashMap},
    time::{Duration, Instant},
};

const PROJECT: &str = "com.docker.compose.project";
const SERVICE: &str = "com.docker.compose.service";
const DOMAIN: &str = "dev.roka.domain";
const PORT: &str = "dev.roka.port";
#[cfg(target_os = "linux")]
pub(crate) const LABELS: [&str; 4] = [PROJECT, SERVICE, DOMAIN, PORT];

/// Select a running container by name and optional container-side TCP port.
#[derive(Clone)]
pub struct Selection {
    pub name: String,
    pub target: Option<u16>,
}

impl std::str::FromStr for Selection {
    type Err = String;

    fn from_str(value: &str) -> std::result::Result<Self, String> {
        let (name, target) = match value.split_once(':') {
            Some((name, port)) => (
                name,
                Some(
                    port.parse::<u16>()
                        .ok()
                        .filter(|p| *p != 0)
                        .ok_or("expected a container port from 1 to 65535")?,
                ),
            ),
            None => (value, None),
        };
        if name.is_empty() {
            return Err("expected a container name".into());
        }
        Ok(Self {
            name: name.into(),
            target,
        })
    }
}

/// Reuse across inventory refreshes. Only published TCP ports are considered.
/// Unknown ports receive a bounded HTTP HEAD, cached per task for 30 seconds.
#[derive(Default)]
pub struct Discovery {
    probes: HashMap<(String, u16), (Instant, bool)>,
}

fn dns_name(value: &str) -> Option<String> {
    let value = value.to_ascii_lowercase().replace('_', "-");
    (value != "roka"
        && value.len() <= 243
        && value.split('.').all(|s| {
            !s.is_empty()
                && s.len() <= 63
                && !s.starts_with('-')
                && !s.ends_with('-')
                && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        }))
    .then_some(value)
}

impl Discovery {
    async fn detect(&mut self, task: &TaskSummary) -> Option<u16> {
        for port in [80, 8080, 3000, 8000, 5173] {
            if let Some((host, _)) = task.ports.iter().find(|(_, p)| *p == port) {
                return Some(*host);
            }
        }
        for &(host, target) in &task.ports {
            // Avoid sending plaintext to well-known non-HTTP protocols.
            if matches!(
                target,
                22 | 25 | 53 | 443 | 3306 | 5432 | 6379 | 8443 | 27017
            ) {
                continue;
            }
            let key = (task.id.clone(), host);
            let ok = if let Some((_, ok)) = self.probes.get(&key) {
                *ok
            } else {
                let ok = matches!(
                    tokio::time::timeout(
                        Duration::from_millis(300),
                        HttpProbe::default().check_loopback(host)
                    )
                    .await,
                    Ok(Ok(true))
                );
                self.probes.insert(key, (Instant::now(), ok));
                ok
            };
            if ok {
                return Some(host);
            }
        }
        None
    }

    /// Map bare DNS names to loopback ports. A service alias follows the first
    /// available replica. Container names take precedence over custom aliases.
    pub async fn routes(
        &mut self,
        tasks: &[TaskSummary],
        selection: &[Selection],
    ) -> Result<BTreeMap<String, u16>, String> {
        self.probes
            .retain(|_, (at, _)| at.elapsed() < Duration::from_secs(30));
        let mut tasks: Vec<_> = tasks.iter().filter(|t| t.state == "running").collect();
        tasks.sort_by_key(|t| &t.name);
        let mut result = BTreeMap::new();
        let mut services = BTreeMap::new();
        let mut aliases = BTreeMap::new();
        for task in tasks {
            let selected = selection.iter().find(|s| s.name == task.name);
            if !selection.is_empty() && selected.is_none() {
                continue;
            }
            let labels = &task.routing_labels;
            let port = if let Some(port) = selected.and_then(|s| s.target) {
                task.ports.iter().find(|(_, p)| *p == port).map(|p| p.0)
            } else if let Some(value) = labels.get(PORT) {
                if value == "off" {
                    continue;
                }
                let target = value
                    .parse::<u16>()
                    .map_err(|_| format!("{}: invalid {PORT}", task.name))?;
                task.ports.iter().find(|(_, p)| *p == target).map(|p| p.0)
            } else if selected.is_some() {
                match task.ports.as_slice() {
                    [(host, _)] => Some(*host),
                    _ => None,
                }
            } else {
                self.detect(task).await
            };
            let Some(host) = port else {
                if selected.is_some() || labels.contains_key(PORT) {
                    return Err(format!(
                        "{}: specify one published TCP port as NAME:PORT",
                        task.name
                    ));
                }
                continue;
            };
            if let Some(name) = dns_name(&task.name)
                && result.insert(name.clone(), host).is_some()
            {
                return Err(format!("multiple containers match {name}"));
            }
            // Explicit selection also controls mDNS. Never advertise further
            // aliases supplied by a selected container.
            if selected.is_some() {
                continue;
            }
            if let (Some(service), Some(project)) = (labels.get(SERVICE), labels.get(PROJECT))
                && let Some(name) = dns_name(&format!("{service}.{project}"))
            {
                services.entry(name).or_insert(host);
            }
            if let Some(names) = labels.get(DOMAIN) {
                for alias in names.split(',') {
                    let name = dns_name(alias.trim())
                        .ok_or_else(|| format!("{}: invalid or reserved {DOMAIN}", task.name))?;
                    aliases.entry(name).or_insert(host);
                }
            }
        }
        for (name, port) in services.into_iter().chain(aliases) {
            result.entry(name).or_insert(port);
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    #[tokio::test]
    async fn discovers_unusual_http_ports_compose_names_and_explicit_aliases() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0; 1024];
            let n = stream.read(&mut buf).await.unwrap();
            assert!(buf[..n].starts_with(b"HEAD "));
            stream
                .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
        });
        let task = TaskSummary {
            id: "id".into(),
            name: "shop-api-1".into(),
            state: "running".into(),
            image: String::new(),
            ports: vec![(port, 9123)],
            udp_ports: vec![],
            routing_labels: BTreeMap::from([
                (PROJECT.into(), "shop".into()),
                (SERVICE.into(), "api".into()),
                (DOMAIN.into(), "custom,backend.dev".into()),
            ]),
        };
        let mut discovery = Discovery::default();
        let selected = discovery
            .routes(
                std::slice::from_ref(&task),
                &["shop-api-1:9123".parse().unwrap()],
            )
            .await
            .unwrap();
        assert_eq!(selected, BTreeMap::from([("shop-api-1".into(), port)]));
        let map = discovery.routes(&[task], &[]).await.unwrap();
        for key in ["shop-api-1", "api.shop", "custom", "backend.dev"] {
            assert_eq!(map[key], port);
        }
        server.await.unwrap();
        assert!(dns_name("<script>").is_none());
        assert!(dns_name("roka").is_none());
    }
}
