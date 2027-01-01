use crate::{
    api::*,
    images,
    resources::{Resources, fresh_id},
};
use roka_oci::service::{Mount, Network, PublishedPort, Service};
use serde_json::{Value, json};

fn setting(v: &Value, k: &str) -> Option<String> {
    v[k].as_str().filter(|s| !s.is_empty()).map(String::from)
}
fn nonzero(v: &Value, k: &str) -> Option<String> {
    v[k].as_i64().filter(|&n| n != 0).map(|n| n.to_string())
}

fn validate(v: &Value) -> Result<()> {
    // Compose creates a temporary task before removing and renaming its
    // predecessor. Reject early since the supervisor has no rename operation.
    if v["Labels"].get("com.docker.compose.replace").is_some() {
        return Err(unsupported(
            "replacement by rename. Run compose down before applying a changed service",
        ));
    }
    let h = &v["HostConfig"];
    if v["OpenStdin"] == true || v["AttachStdin"] == true || v["Tty"] == true {
        return Err(unsupported("interactive container creation"));
    }
    if h["Privileged"] == true
        || h["PublishAllPorts"] == true
        || h["Init"] == true
        || !matches!(string(h, "PidMode"), "" | "private")
        || !matches!(string(h, "IpcMode"), "" | "private")
        || !matches!(string(h, "UTSMode"), "" | "private")
        || !matches!(string(h, "UsernsMode"), "" | "private")
        || !matches!(string(h, "Runtime"), "" | "runc")
        || !matches!(string(&h["LogConfig"], "Type"), "" | "json-file" | "local")
    {
        return Err(unsupported(
            "requested privileges, namespaces or runtime settings",
        ));
    }
    for k in [
        "CapAdd",
        "Devices",
        "DeviceRequests",
        "DeviceCgroupRules",
        "SecurityOpt",
        "GroupAdd",
        "Ulimits",
        "VolumesFrom",
        "Links",
        "Sysctls",
        "Tmpfs",
        "StorageOpt",
    ] {
        if !array(&h[k]).is_empty() || h[k].as_object().is_some_and(|obj| !obj.is_empty()) {
            return Err(unsupported(k));
        }
    }
    Ok(())
}

fn network(s: &mut Service, h: &Value, config: &Value, resources: &Resources) -> Result<()> {
    let mode = string(h, "NetworkMode");
    let endpoints = &config["EndpointsConfig"];
    let mut names: Vec<_> = endpoints
        .as_object()
        .into_iter()
        .flat_map(|obj| obj.keys())
        .map(String::as_str)
        .collect();
    if !matches!(mode, "" | "default" | "bridge") && !names.contains(&mode) {
        names.push(mode)
    }
    let mut settings = json!({});
    for name in names {
        if matches!(name, "default" | "bridge") {
            continue;
        }
        if matches!(name, "host" | "none") || name.starts_with("container:") {
            return Err(unsupported("this network mode"));
        }
        let record = resources.network(name)?;
        let name = string(record, "Name");
        let ep = &endpoints[name];
        if ep["IPAMConfig"].as_object().is_some_and(|v| !v.is_empty())
            || !string(ep, "MacAddress").is_empty()
        {
            return Err(unsupported("static network addresses"));
        }
        let mut net = Network::named(format!("docker-{name}"));
        net.internal = record["Internal"] == true;
        net.ipv6 = record["EnableIPv6"] == true;
        net.aliases = strings(&ep["Aliases"])?;
        let task = s.name.as_ref().unwrap();
        if !net.aliases.contains(task) {
            net.aliases.push(task.clone());
        }
        settings[name] = json!({"NetworkID":record["Id"],"Aliases":net.aliases});
        s.networks.push(net);
    }
    s.labels
        .push(("sh.roka.docker.networks".into(), settings.to_string()));
    Ok(())
}
fn mounts(s: &mut Service, h: &Value, resources: &mut Resources) -> Result<()> {
    let mut spec = array(&h["Mounts"]).to_vec();
    for bind in strings(&h["Binds"])? {
        let fields: Vec<_> = bind.split(':').collect();
        let (src, dst, read_only) = match fields.as_slice() {
            [src, dst] | [src, dst, "rw"] => (*src, *dst, false),
            [src, dst, "ro"] => (*src, *dst, true),
            _ => return Err(unsupported("anonymous volumes or these bind options")),
        };
        spec.push(json!({"Type":if src.starts_with('/'){"bind"}else{"volume"},"Source":src,"Target":dst,"ReadOnly":read_only}));
    }
    for m in spec {
        let src = string(&m, "Source");
        let target = string(&m, "Target").to_owned();
        let read_only = m["ReadOnly"] == true;
        let mount = match string(&m, "Type") {
            "bind" => {
                if std::path::Path::new("/etc/roka/macos-guest").exists() {
                    return Err(unsupported("bind mounts over the Mac Docker socket"));
                }
                Mount::bind(src, &target, read_only).map_err(bad)?
            }
            "volume" => {
                let options = &m["VolumeOptions"];
                if !options["DriverConfig"].is_null() || !string(options, "Subpath").is_empty() {
                    return Err(unsupported("volume driver options or subpaths"));
                }
                resources.volume(src, &options["Labels"])?;
                s.volume_project = Some("docker".into());
                Mount::Volume {
                    source: format!("docker_{src}"),
                    target,
                    read_only,
                    nocopy: options["NoCopy"] == true,
                }
            }
            _ => return Err(unsupported("this mount type")),
        };
        s.mounts.push(mount);
    }
    Ok(())
}
fn ports(s: &mut Service, h: &Value) -> Result<()> {
    if let Some(bindings) = h["PortBindings"].as_object() {
        for (key, ports) in bindings {
            let (target, protocol) = key.split_once('/').unwrap_or((key, "tcp"));
            let target = target
                .parse::<u16>()
                .map_err(|_| bad("invalid container port"))?;
            for port in array(ports) {
                if !matches!(string(port, "HostIp"), "" | "127.0.0.1" | "0.0.0.0") {
                    return Err(unsupported("non-loopback host addresses"));
                }
                let host = match string(port, "HostPort") {
                    "" | "0" => None,
                    raw => Some(raw.parse::<u16>().map_err(|_| bad("invalid host port"))?),
                };
                let mapping = PublishedPort { host, target };
                match protocol {
                    "tcp" => s.ports.push(mapping),
                    "udp" => s.udp_ports.push(mapping),
                    _ => return Err(unsupported("port protocol")),
                }
            }
        }
    }
    Ok(())
}
pub fn service(cfg: &Value, q: &Query, resources: &mut Resources) -> Result<Service> {
    validate(cfg)?;
    let image = string(cfg, "Image");
    let name = match q.get("name").trim_start_matches('/') {
        "" => format!("docker-{}", &fresh_id()?[..12]),
        name => name.into(),
    };
    let mut s = Service::new(&images::source(image)?, Some(&name));
    let h = &cfg["HostConfig"];
    s.labels.push(("sh.roka.docker.image".into(), image.into()));
    if h["AutoRemove"] == true {
        s.labels.push(("sh.roka.docker.rm".into(), "true".into()));
    }
    if let Some(labels) = cfg["Labels"].as_object() {
        for (k, v) in labels {
            if k.starts_with("sh.roka.") {
                return Err(bad("reserved Roka label"));
            }
            s.labels.push((
                k.clone(),
                v.as_str()
                    .ok_or_else(|| bad("expected a string label"))?
                    .into(),
            ));
        }
    }
    if let Some(hostname) = setting(cfg, "Hostname") {
        s.set_hostname(hostname).map_err(bad)?;
    }
    s.user = setting(cfg, "User");
    s.workdir = setting(cfg, "WorkingDir");
    s.program.command = strings(&cfg["Cmd"])?;
    if !cfg["Entrypoint"].is_null() {
        let args = strings(&cfg["Entrypoint"])?;
        s.program.entrypoint = Some(if args == [""] { vec![] } else { args });
    }
    for env in strings(&cfg["Env"])? {
        let (key, value) = env
            .split_once('=')
            .ok_or_else(|| bad("environment entries must be KEY=value"))?;
        s.env.push((key.into(), value.into()));
    }
    s.read_only = h["ReadonlyRootfs"] == true;
    s.cap_drop = strings(&h["CapDrop"])?;
    s.dns = strings(&h["Dns"])?;
    s.dns_options = strings(&h["DnsOptions"])?;
    s.dns_search = strings(&h["DnsSearch"])?;
    s.extra_hosts = strings(&h["ExtraHosts"])?;
    s.stop_timeout = cfg["StopTimeout"].as_u64();
    s.stop_signal = setting(cfg, "StopSignal");
    s.restart = setting(&h["RestartPolicy"], "Name").filter(|v| v != "no");
    if s.restart.is_some() && h["AutoRemove"] == true {
        return Err(bad("restart conflicts with auto-remove"));
    }
    let hc = &cfg["Healthcheck"];
    let test = strings(&hc["Test"])?;
    match test.split_first() {
        None => {}
        Some((v, _)) if v == "NONE" => s.health.disabled = true,
        Some((v, args)) if v == "CMD" && !args.is_empty() => s.health.command = Some(args.to_vec()),
        Some((v, [cmd])) if v == "CMD-SHELL" => {
            s.health.command = Some(vec!["/bin/sh".into(), "-c".into(), cmd.clone()])
        }
        _ => return Err(bad("invalid health check")),
    }
    let duration = |k| nonzero(hc, k).map(|v| format!("{v}ns"));
    s.health.interval = duration("Interval");
    s.health.timeout = duration("Timeout");
    s.health.retries = nonzero(hc, "Retries");
    s.health.start_period = duration("StartPeriod");
    s.limits.memory = nonzero(h, "Memory");
    s.limits.swap = nonzero(h, "MemorySwap");
    s.limits.memory_reservation = nonzero(h, "MemoryReservation");
    s.limits.pids = nonzero(h, "PidsLimit");
    s.limits.cpu_period = nonzero(h, "CpuPeriod");
    s.limits.cpu_quota = nonzero(h, "CpuQuota");
    s.limits.cpu_shares = nonzero(h, "CpuShares");
    s.limits.cpuset = setting(h, "CpusetCpus");
    s.limits.shm_size = nonzero(h, "ShmSize");
    if let Some(n) = h["NanoCpus"].as_i64().filter(|n| *n != 0) {
        s.limits.cpus = Some((n as f64 / 1e9).to_string());
    }
    ports(&mut s, h)?;
    if std::path::Path::new("/etc/roka/macos-guest").exists()
        && (!s.udp_ports.is_empty() || s.ports.iter().any(|p| p.host.is_some_and(|v| v < 1024)))
    {
        return Err(unsupported(
            "UDP and privileged ports over the Mac Docker socket",
        ));
    }
    network(&mut s, h, &cfg["NetworkingConfig"], resources)?;
    mounts(&mut s, h, resources)?;
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn translate(cfg: Value) -> Result<Service> {
        service(
            &cfg,
            &Query::parse("name=web").unwrap(),
            &mut Resources::default(),
        )
    }
    #[test]
    fn compose_service_uses_runtime_health_and_random_port() {
        let s = translate(json!({
            "Image":"alpine","Cmd":["sleep","60"],"Env":["TOKEN=a=b"],
            "Labels":{"com.docker.compose.project":"example"},
            "Healthcheck":{"Test":["CMD","true"],"Interval":1_500_000_000},
            "HostConfig":{"PortBindings":{"8080/tcp":[{"HostIp":"","HostPort":"0"}]}}
        }))
        .unwrap();
        assert_eq!(s.image, "tag:docker.io/library/alpine:latest");
        assert_eq!(s.env, [("TOKEN".into(), "a=b".into())]);
        assert_eq!(s.health.interval.as_deref(), Some("1500000000ns"));
        assert_eq!(s.ports[0].host, None);
        assert_eq!(s.ports[0].target, 8080);
        #[cfg(target_os = "linux")]
        roka_oci::spec::Spec::try_from(s).unwrap();
    }
    #[test]
    fn refuse_escalation_or_replacement_before_creating_task() {
        for host in [
            json!({"Privileged":true}),
            json!({"NetworkMode":"host"}),
            json!({"PidMode":"host"}),
            json!({"CapAdd":["SYS_ADMIN"]}),
            json!({"Binds":["/tmp:/mnt:rshared"]}),
            json!({"PortBindings":{"80/tcp":[{"HostIp":"192.0.2.2"}]}}),
        ] {
            assert!(translate(json!({"Image":"alpine","HostConfig":host})).is_err());
        }
        for k in [
            "com.docker.compose.replace",
            "sh.roka.docker.image",
            "sh.roka.managed",
        ] {
            assert!(translate(json!({"Image":"alpine","Labels":{k:"value"}})).is_err());
        }
    }
}
