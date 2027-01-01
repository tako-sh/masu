use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    path::PathBuf,
};

use super::{Network, NetworkSpec, PublishedPort, native_gateway};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NetworkState {
    pub namespace: PathBuf,
    pub ports: Vec<PublishedPort>,
    pub resolv_conf: String,
    pub hosts: String,
    pub ip: Ipv4Addr,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Bridge {
    name: String,
    interface: String,
    gateway: Ipv4Addr,
    internal: bool,
    ipv6: bool,
    dns: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Attachment {
    bridge: Bridge,
    ip: Ipv4Addr,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Lease {
    pub state: NetworkState,
    pub request: Value,
    pub native: Option<String>,
    links: Vec<Attachment>,
    #[serde(default)]
    pub direct: bool,
}

impl Lease {
    /// Accept only a complete status map. A helper silently omitting a link
    /// or an address would otherwise leave an unreachable task marked ready.
    pub(super) fn verify_setup(&self, output: &[u8]) -> Result<(), String> {
        let status: Value = serde_json::from_slice(output).map_err(|_| "Invalid network status")?;
        for (index, link) in self.links.iter().enumerate() {
            let network = &status[&link.bridge.name];
            let interface = &network["interfaces"][format!("eth{index}")];
            if interface["mac_address"] != mac(link.ip) {
                return Err(format!("Unexpected MAC address on {}", link.bridge.name));
            }
            let subnets = &interface["subnets"];
            let has = |cidr: String| {
                subnets
                    .as_array()
                    .is_some_and(|entries| entries.iter().any(|item| item["ipnet"] == cidr))
            };
            if !has(format!("{}/24", link.ip))
                || (link.bridge.ipv6 && !has(format!("{}/64", ula(link.ip))))
            {
                return Err(format!(
                    "Incomplete address assignment on {}",
                    link.bridge.name
                ));
            }
            if link.bridge.dns
                && !network["dns_server_ips"]
                    .as_array()
                    .is_some_and(|servers| servers.contains(&json!(link.bridge.gateway)))
            {
                return Err(format!("Missing service DNS on {}", link.bridge.name));
            }
        }
        Ok(())
    }
}

fn token(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        && !name.starts_with(['.', '-'])
}

fn address(gateway: Ipv4Addr, host: u8) -> Ipv4Addr {
    let [a, b, c, _] = gateway.octets();
    Ipv4Addr::new(a, b, c, host)
}

// A bridge can outlive hundreds of replacements. Linux and peer containers
// may still consider the previous occupant reachable when we reuse its IP.
// Keep the Ethernet address stable for the slot, including its IPv6 alias.
// 02 is locally administered and unicast. Allocation excludes all live IPs.
fn mac(ip: Ipv4Addr) -> String {
    let [a, b, c, d] = ip.octets();
    format!("02:74:{a:02x}:{b:02x}:{c:02x}:{d:02x}")
}

fn ula(ip: Ipv4Addr) -> Ipv6Addr {
    let [_, a, b, c] = ip.octets();
    Ipv6Addr::new(
        0xfd42,
        0x746b,
        u16::from_be_bytes([a, b]),
        0,
        0,
        0,
        0,
        c.into(),
    )
}

pub(crate) fn validate_networks(networks: &[Network]) -> Result<(), String> {
    let mut names = HashSet::new();
    let mut native = false;
    for net in networks {
        if !token(&net.name) || net.aliases.iter().any(|s| !token(s)) {
            return Err("Invalid network name or alias".into());
        }
        if !names.insert(&net.name) {
            return Err("Duplicate network attachment".into());
        }
        if !net.dns && !net.aliases.is_empty() {
            return Err("Network aliases require service DNS".into());
        }
        if let Some(id) = &net.native_id {
            native_gateway(id)?;
            if native {
                return Err("Multiple native gateways".into());
            }
            if !net.internal || net.dns || net.ipv6 {
                return Err("Invalid native service network".into());
            }
            native = true;
        }
    }
    if native && networks.len() == 1 {
        return Err("A task must have a private app network".into());
    }
    Ok(())
}

fn allocate(net: &Network, occupied: &[&Attachment]) -> Result<Attachment, String> {
    let digest = Sha256::digest(net.name.as_bytes());
    let existing = occupied.iter().find(|a| a.bridge.name == net.name);
    let (interface, gateway) = if let Some(id) = &net.native_id {
        (super::native_bridge_name(id)?, native_gateway(id)?)
    } else {
        let interface = format!("tkb{}", hex::encode(&digest[..6]));
        let gateway = if let Some(link) = existing {
            link.bridge.gateway
        } else {
            // Stay outside slirp's 10.0.2/24 and the managed service subnet.
            let first = u16::from_be_bytes([digest[6], digest[7]]);
            (0..32768)
                .map(|n| {
                    let [a, b] = first.wrapping_add(n).to_be_bytes();
                    Ipv4Addr::new(10, 128 + (a % 128), b, 1)
                })
                .find(|ip| !occupied.iter().any(|a| a.bridge.gateway == *ip))
                .ok_or("No free task subnet")?
        };
        (interface, gateway)
    };
    let bridge = Bridge {
        name: net.name.clone(),
        interface,
        gateway,
        internal: net.internal,
        ipv6: net.ipv6,
        dns: net.dns,
    };
    if occupied.iter().any(|a| {
        a.bridge != bridge
            && (a.bridge.name == bridge.name
                || a.bridge.interface == bridge.interface
                || a.bridge.gateway == bridge.gateway)
    }) {
        return Err(format!("Conflicting network definition for {}", net.name));
    }
    // The upper half of a native bridge belongs to private service addresses.
    let end = if net.native_id.is_some() { 127 } else { 254 };
    let ip = (2..=end)
        .map(|n| address(gateway, n))
        .find(|ip| !occupied.iter().any(|a| a.ip == *ip))
        .ok_or_else(|| format!("Network {} is full", net.name))?;
    Ok(Attachment { bridge, ip })
}

pub(super) fn build(
    id: &str,
    spec: &NetworkSpec,
    namespace: PathBuf,
    leases: &HashMap<String, Lease>,
) -> Result<Lease, String> {
    let mut links = Vec::new();
    let mut networks = json!({});
    let mut info = json!({});
    let mut nameservers = Vec::new();
    let mut native = None;
    let mut native_ip = None;
    // Standalone links never share a subnet with project bridges (10.128/9)
    // or native service gateways. Probe collisions under the lease lock.
    if spec.networks.is_empty() {
        let first = u32::from_str_radix(&id[..8], 16).map_err(|_| "Invalid task ID")?;
        let mut address = None;
        for n in 0..(1 << 19) {
            let ip = Ipv4Addr::from(0x0a60_0002 | ((first.wrapping_add(n) & 0x7ffff) << 2));
            if !leases.values().any(|l| l.state.ip == ip)
                && super::direct::peer_index(ip)
                    .map_err(|e| e.to_string())?
                    .is_none()
            {
                address = Some(ip);
                break;
            }
        }
        let ip = address.ok_or("No free standalone subnet")?;
        let hostname = spec.hostname.as_deref().unwrap_or(&id[..12]);
        if !token(hostname) {
            return Err("Invalid container hostname".into());
        }
        let upstreams = if spec.dns.is_empty() {
            vec!["10.0.2.3".into()]
        } else {
            spec.dns
                .iter()
                .map(|s| {
                    s.parse::<IpAddr>()
                        .map(|ip| ip.to_string())
                        .map_err(|_| "Invalid DNS address")
                })
                .collect::<Result<Vec<_>, _>>()?
        };
        return Ok(Lease {
            state: NetworkState {
                namespace,
                ip,
                ports: spec.ports.clone(),
                resolv_conf: resolver(spec, &upstreams)?,
                hosts: hosts(spec, hostname, ip, Ipv4Addr::from(u32::from(ip) - 1))?,
            },
            direct: true,
            request: json!({"container_id":id}),
            native: None,
            links,
        });
    }
    let specs = &spec.networks;
    validate_networks(specs)?;
    for (idx, net) in specs.iter().enumerate() {
        let occupied: Vec<_> = leases
            .values()
            .flat_map(|l| &l.links)
            .chain(&links)
            .collect();
        let link = allocate(net, &occupied)?;
        let b = &link.bridge;
        if let Some(ident) = &net.native_id {
            // Interfaces use only the first 12 hex digits. Even two IDs
            // deriving the same gateway and name must never share a relay.
            if leases
                .values()
                .filter_map(|l| l.native.as_ref())
                .any(|other| other != ident && other.starts_with(&ident[..12]))
            {
                return Err("Conflicting native network identity".into());
            }
            native = Some(ident.clone());
            native_ip = Some(b.gateway);
        } else if b.dns {
            nameservers.push(b.gateway.to_string());
        }
        let mut ips = vec![link.ip.to_string()];
        let mut subnets =
            vec![json!({"subnet":format!("{}/24",address(b.gateway,0)),"gateway":b.gateway})];
        if b.ipv6 {
            ips.push(ula(link.ip).to_string());
            subnets.push(json!({"subnet":format!("{}/64",ula(address(b.gateway,0))),"gateway":ula(b.gateway)}));
        }
        networks[&b.name] = json!({
            "interface_name":format!("eth{idx}"), "static_ips":ips,
            "static_mac":mac(link.ip), "aliases":net.aliases
        });
        info[&b.name] = json!({
            "id":hex::encode(Sha256::digest(b.name.as_bytes())),"name":b.name,
            "network_interface":b.interface,"driver":"bridge","internal":b.internal,
            "dns_enabled":b.dns,"ipv6_enabled":b.ipv6,"subnets":subnets,
            "options":{"isolate":"true","metric":(100+idx).to_string()}
        });
        links.push(link);
    }
    let main = links
        .iter()
        .find(|link| !link.bridge.internal)
        .or_else(|| {
            links
                .iter()
                .zip(specs)
                .find_map(|(link, net)| net.native_id.is_none().then_some(link))
        })
        .ok_or("A task must have a private app network")?;
    let upstreams = if let Some(ip) = native_ip {
        vec![ip.to_string()]
    } else if spec.dns.is_empty() {
        vec!["10.0.2.3".into()]
    } else {
        spec.dns
            .iter()
            .map(|s| {
                s.parse::<IpAddr>()
                    .map(|ip| ip.to_string())
                    .map_err(|_| "Invalid DNS address")
            })
            .collect::<Result<Vec<_>, _>>()?
    };
    if nameservers.is_empty() {
        nameservers.clone_from(&upstreams);
    }
    let hostname = spec.hostname.as_deref().unwrap_or(&id[..id.len().min(12)]);
    if !token(hostname) {
        return Err("Invalid container hostname".into());
    }
    let request = json!({"container_id":id,"container_name":id,"container_hostname":hostname,
        "networks":networks,"network_info":info,"dns_servers":upstreams});
    let state = NetworkState {
        namespace,
        ports: spec.ports.clone(),
        ip: main.ip,
        resolv_conf: resolver(spec, &nameservers)?,
        hosts: hosts(spec, hostname, main.ip, main.bridge.gateway)?,
    };
    Ok(Lease {
        state,
        direct: false,
        request,
        native,
        links,
    })
}

fn resolver(spec: &NetworkSpec, servers: &[String]) -> Result<String, String> {
    let mut out = String::new();
    for server in servers.iter().take(3) {
        out += &format!("nameserver {server}\n");
    }
    for (key, values) in [("search", &spec.dns_search), ("options", &spec.dns_options)] {
        if values.iter().any(|v| {
            v.is_empty()
                || v.bytes()
                    .any(|c| !c.is_ascii_alphanumeric() && !b"._-:".contains(&c))
        }) {
            return Err("Invalid resolver option".into());
        }
        if !values.is_empty() {
            out += &format!("{key} {}\n", values.join(" "));
        }
    }
    Ok(out)
}

fn hosts(
    spec: &NetworkSpec,
    name: &str,
    ip: Ipv4Addr,
    gateway: Ipv4Addr,
) -> Result<String, String> {
    let configured = std::env::var_os("ROKA_HOST_GATEWAY");
    let address = configured
        .as_ref()
        .map(|value| value.to_str().ok_or("Invalid ROKA_HOST_GATEWAY"))
        .transpose()?;
    hosts_with_gateway(spec, name, ip, gateway, address)
}

// slirp deliberately disables host loopback. The optional address is a
// routable host interface supplied by the supervisor, never an access grant.
fn hosts_with_gateway(
    spec: &NetworkSpec,
    name: &str,
    ip: Ipv4Addr,
    gateway: Ipv4Addr,
    configured: Option<&str>,
) -> Result<String, String> {
    const DOCKER_HOST: &str = "host.docker.internal";
    let eligible = spec.networks.is_empty()
        || spec
            .networks
            .iter()
            .any(|n| !n.internal && n.native_id.is_none());
    let host_ip = configured
        .filter(|_| eligible)
        .map(|value| {
            value
                .parse::<Ipv4Addr>()
                .ok()
                .filter(|ip| {
                    !ip.is_loopback()
                        && !ip.is_unspecified()
                        && !ip.is_broadcast()
                        && !ip.is_multicast()
                        && !ip.is_link_local()
                })
                .ok_or("ROKA_HOST_GATEWAY requires a routable host IPv4 address")
        })
        .transpose()?;
    let mut explicit = name.eq_ignore_ascii_case(DOCKER_HOST);
    let mut out = format!(
        "127.0.0.1 localhost\n::1 localhost ip6-localhost ip6-loopback\n{} {name}\n",
        ip
    );
    for entry in &spec.extra_hosts {
        let (host, value) = entry
            .split_once(['=', ':'])
            .ok_or("Expected extra_hosts name and address")?;
        if !token(host) {
            return Err("Invalid extra_hosts name".into());
        }
        let docker_host = host.trim_end_matches('.').eq_ignore_ascii_case(DOCKER_HOST);
        explicit |= docker_host;
        let ip = if value == "host-gateway" {
            IpAddr::V4(if docker_host {
                host_ip.unwrap_or(gateway)
            } else {
                gateway
            })
        } else {
            value
                .trim_matches(['[', ']'])
                .parse()
                .map_err(|_| "Invalid extra_hosts address")?
        };
        out += &format!("{ip} {host}\n");
    }
    if !explicit && let Some(host_ip) = host_ip {
        out += &format!("{host_ip} {DOCKER_HOST}\n");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configured_host_requires_egress_and_preserves_explicit_etc_hosts() {
        let mut spec = NetworkSpec::default();
        let render = |spec: &NetworkSpec, configured| {
            hosts_with_gateway(
                spec,
                "app",
                "10.96.0.2".parse().unwrap(),
                "10.96.0.1".parse().unwrap(),
                configured,
            )
        };
        let host = Some("192.168.5.6");
        assert!(
            !render(&spec, None)
                .unwrap()
                .contains("host.docker.internal")
        );
        assert!(
            render(&spec, host)
                .unwrap()
                .contains("192.168.5.6 host.docker.internal")
        );
        for invalid in [
            "0.0.0.0",
            "127.0.0.1",
            "169.254.0.1",
            "::1",
            "foo",
            "239.1.0.1",
        ] {
            assert!(render(&spec, Some(invalid)).is_err());
        }
        let mut private = project("internal");
        private.internal = true;
        spec.networks.push(private);
        assert!(
            !render(&spec, host)
                .unwrap()
                .contains("host.docker.internal")
        );
        spec.networks.push(project("external"));
        assert!(
            render(&spec, host)
                .unwrap()
                .contains("192.168.5.6 host.docker.internal")
        );
        spec.extra_hosts
            .push("host.docker.internal:192.168.9.9".into());
        let hosts = render(&spec, host).unwrap();
        assert!(!hosts.contains("192.168.5.6"));
        assert!(hosts.contains("192.168.9.9 host.docker.internal"));
        spec.extra_hosts[0] = "host.docker.internal:host-gateway".into();
        assert!(
            render(&spec, host)
                .unwrap()
                .contains("192.168.5.6 host.docker.internal")
        );
    }

    fn project(name: &str) -> Network {
        Network {
            name: name.into(),
            dns: true,
            aliases: vec!["web".into()],
            ..Default::default()
        }
    }

    fn plan(id: u64, spec: &NetworkSpec, leases: &HashMap<String, Lease>) -> Result<Lease, String> {
        build(&format!("{id:064x}"), spec, PathBuf::from("/netns"), leases)
    }

    #[test]
    fn standalone_links_reserve_disjoint_subnets_until_removal() {
        let spec = NetworkSpec {
            extra_hosts: vec!["gateway:host-gateway".into()],
            ..Default::default()
        };
        let mut leases = HashMap::new();
        let first = plan(1, &spec, &leases).unwrap();
        assert!(first.direct && first.links.is_empty());
        assert_eq!(first.state.ip, Ipv4Addr::new(10, 96, 0, 2));
        assert!(first.state.hosts.contains("10.96.0.1 gateway"));
        assert_eq!(first.state.resolv_conf, "nameserver 10.0.2.3\n");
        leases.insert("one".into(), first);
        let second = plan(2, &spec, &leases).unwrap();
        assert_eq!(second.state.ip, Ipv4Addr::new(10, 96, 0, 6));
        assert!(crate::network::direct::valid(second.state.ip));
        assert!(!crate::network::direct::valid(Ipv4Addr::new(10, 128, 0, 2)));
        assert!(!crate::network::direct::valid(Ipv4Addr::new(10, 96, 0, 1)));
    }

    #[test]
    fn leases_isolate_projects_and_share_replica_aliases_without_reusing_live_ips() {
        let mut leases = HashMap::new();
        let mut spec = NetworkSpec {
            networks: vec![project("first")],
            ..Default::default()
        };
        let old = plan(1, &spec, &leases).unwrap();
        leases.insert("old".into(), old.clone());
        let new = plan(2, &spec, &leases).unwrap();
        assert_eq!(old.links[0].bridge, new.links[0].bridge);
        assert_ne!(old.state.ip, new.state.ip);
        assert_eq!(new.request["networks"]["first"]["aliases"], json!(["web"]));
        assert_eq!(
            new.request["network_info"]["first"]["options"]["isolate"],
            "true"
        );
        spec.networks[0].internal = true;
        assert!(plan(3, &spec, &leases).is_err());
        spec.networks = vec![project("unrelated")];
        let other = plan(3, &spec, &leases).unwrap();
        assert_ne!(old.links[0].bridge.gateway, other.links[0].bridge.gateway);
        assert_ne!(
            old.links[0].bridge.interface,
            other.links[0].bridge.interface
        );
    }

    #[test]
    fn standalone_service_keeps_local_dns_and_forwards_remote_queries_to_its_gateway() {
        use crate::service::{Network, Service};
        let id = "00112233445566778899aabbccddeeff";
        let mut web = Service::new("example/web", Some("web"));
        let mut private = Network::named("apps".into());
        private.aliases.push("frontend".into());
        web.networks = vec![private, Network::native("services".into(), id.into())];
        let spec = crate::spec::Spec::try_from(web).unwrap();
        let lease = plan(1, &spec.network, &HashMap::new()).unwrap();
        assert_eq!(lease.native.as_deref(), Some(id));
        assert_eq!(
            lease.request["dns_servers"],
            json!([native_gateway(id).unwrap()])
        );
        assert_eq!(
            lease.request["networks"]["apps"]["aliases"],
            json!(["frontend"])
        );
        assert_eq!(lease.request["networks"]["services"]["aliases"], json!([]));
        assert_eq!(
            lease.state.resolv_conf,
            format!("nameserver {}\n", lease.links[0].bridge.gateway)
        );
    }

    #[test]
    fn managed_gateway_forwards_project_dns_but_never_registers_shared_aliases() {
        let native = Network {
            name: "services".into(),
            native_id: Some("00112233445566778899aabbccddeeff".into()),
            internal: true,
            ..Default::default()
        };
        let mut spec = NetworkSpec {
            networks: vec![native, project("backend")],
            dns: vec!["8.8.8.8".into()],
            ..Default::default()
        };
        let app = plan(1, &spec, &HashMap::new()).unwrap();
        assert_eq!(app.request["dns_servers"], json!(["10.70.119.1"]));
        assert_eq!(app.state.ip, app.links[1].ip);
        assert_eq!(
            app.state.resolv_conf,
            format!("nameserver {}\n", app.links[1].bridge.gateway)
        );
        spec.networks[1].dns = false;
        spec.networks[1].aliases.clear();
        let worker = plan(2, &spec, &HashMap::new()).unwrap();
        assert_eq!(worker.state.resolv_conf, "nameserver 10.70.119.1\n");
        spec.networks[0].aliases.push("spoof".into());
        assert!(plan(3, &spec, &HashMap::new()).is_err());
    }

    #[test]
    fn native_leases_bind_the_full_identity_to_one_bridge() {
        let id = "00112233445566778899aabbccddeeff";
        let gateway = Network {
            name: "services".into(),
            native_id: Some(id.into()),
            internal: true,
            ..Default::default()
        };
        let mut spec = NetworkSpec {
            networks: vec![project("backend"), gateway],
            ..Default::default()
        };
        let first = plan(1, &spec, &HashMap::new()).unwrap();
        let leases = HashMap::from([("first".into(), first.clone())]);
        let replica = plan(2, &spec, &leases).unwrap();
        assert_eq!(replica.links[1].bridge, first.links[1].bridge);
        assert_ne!(replica.links[1].ip, first.links[1].ip);
        assert_eq!(replica.native.as_deref(), Some(id));
        assert_eq!(
            replica.links[1].bridge.interface,
            crate::network::native_bridge_name(id).unwrap()
        );
        assert_eq!(
            replica.links[1].bridge.gateway,
            crate::network::native_gateway(id).unwrap()
        );
        assert_eq!(
            crate::network::native_relay_name(id).unwrap(),
            format!("roka-private-{id}")
        );
        assert_eq!(
            replica.request["network_info"]["services"]["options"]["isolate"],
            "true"
        );
        assert_eq!(
            replica.request["network_info"]["services"]["dns_enabled"],
            false
        );
        assert_eq!(replica.state.ip, replica.links[0].ip);
        // Same interface and gateway, distinct full relay identity.
        spec.networks[1].native_id = Some("00112233445566778899aabbccddee00".into());
        assert!(plan(2, &spec, &leases).is_err());
        spec.networks[1].native_id = Some(id.into());
        spec.networks[1].name = "other".into();
        assert!(plan(2, &spec, &leases).is_err());
        spec.networks[1] = project("services");
        assert!(plan(2, &spec, &leases).is_err());
    }

    #[test]
    fn dual_stack_resolver_and_hosts_reject_line_injection() {
        let mut net = project("private");
        net.ipv6 = true;
        net.internal = true;
        let mut spec = NetworkSpec {
            networks: vec![net],
            dns_options: vec!["ndots:1".into()],
            dns_search: vec!["svc.test".into()],
            extra_hosts: vec!["example=[2001:db8::1]".into(), "other:127.0.0.2".into()],
            ..Default::default()
        };
        let app = plan(1, &spec, &HashMap::new()).unwrap();
        assert!(
            app.state
                .resolv_conf
                .ends_with("search svc.test\noptions ndots:1\n")
        );
        assert!(
            app.state
                .hosts
                .contains("2001:db8::1 example\n127.0.0.2 other\n")
        );
        let net = &app.request["network_info"]["private"];
        assert_eq!(net["internal"], true);
        assert_eq!(net["ipv6_enabled"], true);
        assert_eq!(net["subnets"].as_array().unwrap().len(), 2);
        assert_eq!(
            app.request["networks"]["private"]["static_ips"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        spec.dns_search
            .push("svc.test\nnameserver 127.0.0.1".into());
        assert!(plan(2, &spec, &HashMap::new()).is_err());
        spec.dns_search.clear();
        spec.extra_hosts.push("app\nother=10.0.2.2".into());
        assert!(plan(3, &spec, &HashMap::new()).is_err());
    }

    #[test]
    fn bridge_reuses_the_mac_with_the_ip_while_a_peer_stays_live() {
        let mut net = project("frontend");
        net.ipv6 = true;
        let spec = NetworkSpec {
            networks: vec![net, project("backend")],
            ..Default::default()
        };
        let mut leases = HashMap::new();
        let old = plan(1, &spec, &leases).unwrap();
        leases.insert("old".into(), old.clone());
        let peer = plan(2, &spec, &leases).unwrap();
        leases.insert("peer".into(), peer.clone());
        leases.remove("old");
        let replacement = plan(3, &spec, &leases).unwrap();
        let mut seen = HashSet::new();
        for link in &old.links {
            let name = &link.bridge.name;
            let address = &old.request["networks"][name]["static_mac"];
            assert_eq!(*address, mac(link.ip));
            assert!(seen.insert(address));
            assert_ne!(*address, peer.request["networks"][name]["static_mac"]);
            assert_eq!(
                old.request["networks"][name],
                replacement.request["networks"][name]
            );
        }
        assert_eq!(mac(Ipv4Addr::new(10, 128, 1, 254)), "02:74:0a:80:01:fe");
    }

    #[test]
    fn helper_must_return_both_families_and_service_dns() {
        let mut net = project("frontend");
        net.ipv6 = true;
        let spec = NetworkSpec {
            networks: vec![net],
            ..Default::default()
        };
        let lease = plan(1, &spec, &HashMap::new()).unwrap();
        let ip = lease.state.ip;
        let status = json!({"frontend":{
            "dns_server_ips":[lease.links[0].bridge.gateway],
            "interfaces":{"eth0":{"mac_address":mac(ip),"subnets":[
                {"ipnet":format!("{ip}/24")},{"ipnet":format!("{}/64",ula(ip))}
            ]}}
        }});
        lease.verify_setup(status.to_string().as_bytes()).unwrap();
        let mut wrong = status.clone();
        wrong["frontend"]["interfaces"]["eth0"]["mac_address"] = json!("02:00:00:00:00:00");
        assert!(lease.verify_setup(wrong.to_string().as_bytes()).is_err());
        for pointer in [
            "/frontend/dns_server_ips",
            "/frontend/interfaces/eth0/mac_address",
            "/frontend/interfaces/eth0/subnets/1",
            "/frontend/interfaces/eth0",
        ] {
            let mut partial = status.clone();
            *partial.pointer_mut(pointer).unwrap() = Value::Null;
            assert!(lease.verify_setup(partial.to_string().as_bytes()).is_err());
        }
    }
}
