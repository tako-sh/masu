//! Translate the supported Compose service fields to a native OCI request.
use crate::{
    Project, Result, Value, array, flag, identifier, keys, map,
    plan::{OWNER, PROJECT, SERVICE, scope},
    read, scalar, text,
};
use roka_oci::service::{Limits, Mount, Network, Program, PublishedPort, Secret, Service};
use std::{path::Path, time::Duration};

pub(crate) fn create(
    project: &Project,
    name: &str,
    s: &Value,
    image: &str,
    launch: bool,
) -> Result<Service> {
    keys(
        s,
        &[
            "image",
            "build",
            "platform",
            "pull_policy",
            "container_name",
            "profiles",
            "scale",
            "depends_on",
            "environment",
            "command",
            "entrypoint",
            "labels",
            "networks",
            "ports",
            "expose",
            "dns",
            "dns_opt",
            "dns_search",
            "extra_hosts",
            "hostname",
            "volumes",
            "tmpfs",
            "secrets",
            "configs",
            "cap_drop",
            "user",
            "working_dir",
            "restart",
            "stop_signal",
            "stop_grace_period",
            "read_only",
            "healthcheck",
            "logging",
            "deploy",
            "cpus",
            "cpuset",
            "cpu_period",
            "cpu_quota",
            "cpu_shares",
            "mem_limit",
            "memswap_limit",
            "mem_reservation",
            "pids_limit",
            "shm_size",
            "oom_score_adj",
            "tty",
            "init",
            "stdin_open",
        ],
    )?;
    let model = &project.model;
    let scope = scope(project.name()?);
    let mut service = Service::new(image, s.get("container_name").map(text).transpose()?);
    service.labels.extend([
        (OWNER.into(), "true".into()),
        (PROJECT.into(), project.name()?.into()),
        (SERVICE.into(), name.into()),
        ("sh.roka.image".into(), image.into()),
    ]);
    if let Some(values) = s.get("labels") {
        for (key, v) in map(values)? {
            if key.starts_with("sh.roka.") || key.starts_with("com.docker.compose.") {
                return Err(format!("reserved label '{key}'"));
            }
            service.labels.push((key.clone(), scalar(v)?));
        }
    }
    let networks = map(&s["networks"])?;
    if networks.is_empty() {
        return Err("expected at least one network".into());
    }
    for (key, attachment) in networks {
        let spec = model["networks"]
            .get(key)
            .ok_or_else(|| format!("undefined network '{key}'"))?;
        keys(attachment, &["aliases"])?;
        let mut network = Network::named(format!("{scope}_{key}"));
        network.internal = flag(spec, "internal")?;
        network.ipv6 = flag(spec, "enable_ipv6")?;
        network.aliases.push(name.into());
        for alias in array(&attachment["aliases"])? {
            let alias = text(alias)?;
            identifier(alias)?;
            if !network.aliases.iter().any(|n| n == alias) {
                network.aliases.push(alias.into());
            }
        }
        service.networks.push(network);
    }
    for port in array(&s["ports"])? {
        keys(
            port,
            &[
                "name",
                "app_protocol",
                "target",
                "published",
                "host_ip",
                "mode",
                "protocol",
            ],
        )?;
        if port["protocol"] != "tcp" || !matches!(text(&port["mode"])?, "host" | "ingress") {
            return Err("only TCP publishing is supported".into());
        }
        if let Some(ip) = port.get("host_ip")
            && ip != "127.0.0.1"
        {
            return Err("only loopback port publications are supported".into());
        }
        let parse = |v: &Value| {
            scalar(v)?
                .parse::<u16>()
                .map_err(|_| "invalid port".to_string())
        };
        let host = port
            .get("published")
            .map(parse)
            .transpose()?
            .filter(|n| *n != 0);
        service.ports.push(PublishedPort {
            host,
            target: parse(&port["target"])?,
        });
    }
    for volume in array(&s["volumes"])? {
        let path = text(&volume["target"])?;
        target(path)?;
        let read_only = flag(volume, "read_only")?;
        service.mounts.push(match text(&volume["type"])? {
            "bind" => {
                keys(volume, &["type", "source", "target", "read_only", "bind"])?;
                if let Some(opts) = volume.get("bind") {
                    keys(opts, &["create_host_path"])?;
                    if flag(opts, "create_host_path")? {
                        return Err("bind source must already exist".into());
                    }
                }
                Mount::bind(text(&volume["source"])?, path, read_only)?
            }
            "volume" => {
                keys(volume, &["type", "source", "target", "read_only", "volume"])?;
                if let Some(opts) = volume.get("volume") {
                    keys(opts, &["nocopy"])?;
                }
                let source = text(
                    volume
                        .get("source")
                        .ok_or("anonymous volumes are unsupported")?,
                )?;
                if model["volumes"].get(source).is_none() {
                    return Err(format!("undefined volume '{source}'"));
                }
                service.volume_project = Some(scope.clone());
                Mount::Volume {
                    source: format!("{scope}_{source}"),
                    target: path.into(),
                    read_only,
                    nocopy: flag(&volume["volume"], "nocopy")?,
                }
            }
            "tmpfs" => {
                keys(volume, &["type", "target", "read_only", "tmpfs"])?;
                let opts = &volume["tmpfs"];
                if !opts.is_null() {
                    keys(opts, &["size", "mode"])?;
                }
                Mount::Tmpfs {
                    noexec: false,
                    uid: None,
                    gid: None,
                    target: path.into(),
                    read_only,
                    size: opts.get("size").map(scalar).transpose()?,
                    mode: opts
                        .get("mode")
                        .map(|v| mount_mode(v, 0o1777))
                        .transpose()?,
                }
            }
            _ => return Err("unsupported mount type".into()),
        });
    }
    service.user = s.get("user").map(scalar).transpose()?;
    if let Some(deploy) = s.get("deploy") {
        keys(deploy, &["replicas", "resources"])?;
        if let Some(limits) = deploy.pointer("/resources/limits") {
            keys(limits, &["cpus", "memory", "pids"])?;
        }
    }
    let limit = |key: &str, resource: &str| {
        s.pointer(&format!("/deploy/resources/limits/{resource}"))
            .or_else(|| s.get(key))
            .map(scalar)
            .transpose()
    };
    service.limits = Limits {
        cpus: limit("cpus", "cpus")?,
        memory: limit("mem_limit", "memory")?,
        swap: s.get("memswap_limit").map(scalar).transpose()?,
        pids: limit("pids_limit", "pids")?,
        ..Default::default()
    };
    service.dns = if let Some(dns) = s["dns"].as_str() {
        vec![dns.into()]
    } else {
        words(&s["dns"])?
    };
    options(s, &mut service)?;
    if let Some(values) = s.get("environment") {
        for (key, value) in map(values)? {
            if !value.is_null() {
                service.env.push((key.clone(), scalar(value)?));
            }
        }
    }
    for kind in ["secrets", "configs"] {
        for mount in array(&s[kind])? {
            keys(mount, &["source", "target", "uid", "gid", "mode"])?;
            let key = text(&mount["source"])?;
            let source = model[kind]
                .get(key)
                .ok_or_else(|| format!("undefined {kind}.{key}"))?;
            keys(source, &["environment", "content", "file"])?;
            let value = match (
                source.get("environment"),
                source.get("content"),
                source.get("file"),
            ) {
                (Some(var), None, None) => {
                    let key = text(var)?;
                    launch
                        .then(|| {
                            project
                                .resource_env
                                .get(key)
                                .cloned()
                                .ok_or("missing resource environment variable")
                        })
                        .transpose()?
                }
                (None, Some(content), None) => {
                    let value = text(content)?;
                    launch.then(|| value.to_owned())
                }
                (None, None, Some(path)) => {
                    let path = text(path)?;
                    launch
                        .then(|| read(&project.directory.join(path)))
                        .transpose()?
                }
                _ => return Err(format!("expected one source for {kind}.{key}")),
            };
            let path = text(&mount["target"])?;
            target(path)?;
            let owner = |key: &str| {
                mount
                    .get(key)
                    .map(scalar)
                    .transpose()?
                    .as_deref()
                    .unwrap_or("0")
                    .parse::<u32>()
                    .map_err(|_| "invalid secret mount permissions".to_string())
            };
            let uid = owner("uid")?;
            let gid = owner("gid")?;
            let mode = mount
                .get("mode")
                .map(|m| mount_mode(m, 0o777))
                .transpose()?
                .unwrap_or(0o444);
            if let Some(value) = value {
                service.secrets.push(Secret {
                    target: path.into(),
                    value,
                    uid,
                    gid,
                    mode,
                });
            }
        }
    }
    service.program = Program {
        entrypoint: s
            .get("entrypoint")
            .filter(|v| !v.is_null())
            .map(words)
            .transpose()?,
        command: words(&s["command"])?,
    };
    if service.program.command.is_empty()
        && service.program.entrypoint.is_none()
        && !s["command"].is_null()
    {
        return Err("clearing an image command requires an explicit entrypoint".into());
    }
    Ok(service)
}
fn target(path: &str) -> Result<()> {
    if !Path::new(path).is_absolute()
        || path.contains([',', ':', '\n', '\r', '\0'])
        || path
            .split('/')
            .skip(1)
            .any(|v| matches!(v, "" | "." | ".."))
    {
        return Err("Expected a clean absolute container mount path".into());
    }
    Ok(())
}

fn parse_duration(value: &Value, field: &str) -> Result<Duration> {
    let invalid = || format!("Invalid Compose {field} duration");
    let mut rest = value
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(invalid)?;
    if rest == "0" {
        return Ok(Duration::ZERO);
    }
    let mut seconds = 0.0f64;
    while !rest.is_empty() {
        let end = rest
            .find(|c: char| !c.is_ascii_digit() && c != '.')
            .ok_or_else(invalid)?;
        let count: f64 = rest[..end].parse().map_err(|_| invalid())?;
        rest = &rest[end..];
        let (unit, multiplier) = [
            ("ms", 0.001),
            ("us", 0.000001),
            ("µs", 0.000001),
            ("ns", 0.000000001),
            ("h", 3600.0),
            ("m", 60.0),
            ("s", 1.0),
        ]
        .into_iter()
        .find(|(unit, _)| rest.starts_with(unit))
        .ok_or_else(invalid)?;
        seconds += count * multiplier;
        rest = &rest[unit.len()..];
    }
    Duration::try_from_secs_f64(seconds).map_err(|_| invalid())
}

// YAML has already decoded numeric modes. Quoted modes are still octal text.
fn mount_mode(value: &Value, max: u64) -> Result<u32> {
    let mode = match value {
        Value::String(s) => u64::from_str_radix(s, 8).ok(),
        _ => value.as_u64(),
    };
    let mode = mode
        .filter(|mode| *mode <= max)
        .ok_or("Invalid mount permissions")?;
    Ok(mode as u32)
}

fn words(value: &Value) -> Result<Vec<String>> {
    array(value)?
        .iter()
        .map(|value| text(value).map(str::to_owned))
        .collect()
}

// Compose accepts human-readable limits. The runtime wire value is bytes.
fn log_bytes(value: &str) -> Result<u64> {
    let digits = value.bytes().take_while(u8::is_ascii_digit).count();
    let scale = match value[digits..].to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "kb" | "ki" | "kib" => 1 << 10,
        "m" | "mb" | "mi" | "mib" => 1 << 20,
        "g" | "gb" | "gi" | "gib" => 1 << 30,
        _ => return Err("Invalid Compose logging max-size unit".into()),
    };
    value[..digits]
        .parse::<u64>()
        .ok()
        .and_then(|v| v.checked_mul(scale))
        .filter(|v| *v > 0)
        .ok_or_else(|| "Invalid Compose logging max-size".into())
}

// Only Compose short syntax is textual. The daemon never interprets it.
fn tmpfs(value: &str) -> Result<Mount> {
    let (path, options) = value.split_once(':').unwrap_or((value, ""));
    target(path)?;
    let (mut read_only, mut noexec, mut uid, mut gid, mut size, mut mode) =
        (false, false, None, None, None, None);
    let mut seen = std::collections::HashSet::new();
    if !options.is_empty() {
        for option in options.split(',') {
            let (key, value) = option.split_once('=').unwrap_or((option, ""));
            if !seen.insert(key) {
                return Err("Duplicate tmpfs option".into());
            }
            match (key, value) {
                ("ro", "") => read_only = true,
                ("rw" | "nosuid" | "nodev", "") => (),
                ("noexec", "") => noexec = true,
                ("mode", _) => mode = Some(mount_mode(&Value::String(value.into()), 0o1777)?),
                ("size", _) => size = Some(value.to_owned()),
                ("uid", _) => uid = Some(value.parse().map_err(|_| "Invalid tmpfs uid")?),
                ("gid", _) => gid = Some(value.parse().map_err(|_| "Invalid tmpfs gid")?),
                _ => return Err("Unsupported tmpfs option".into()),
            }
        }
    }
    Ok(Mount::Tmpfs {
        target: path.into(),
        read_only,
        noexec,
        uid,
        gid,
        size,
        mode,
    })
}

fn options(s: &Value, service: &mut Service) -> Result<()> {
    let setting = |key: &str| s.get(key).map(scalar).transpose();
    if let Some(hostname) = setting("hostname")? {
        service.set_hostname(hostname)?;
    }
    service.workdir = setting("working_dir")?;
    service.restart = match setting("restart")?.as_deref() {
        Some("no") | None => None,
        Some(v @ ("always" | "unless-stopped" | "on-failure")) => Some(v.into()),
        Some(v)
            if v.strip_prefix("on-failure:")
                .is_some_and(|n| n.parse::<u32>().is_ok()) =>
        {
            Some(v.into())
        }
        _ => return Err("invalid restart policy".into()),
    };
    service.stop_signal = setting("stop_signal")?;
    let limits = &mut service.limits;
    limits.cpuset = setting("cpuset")?;
    limits.cpu_period = setting("cpu_period")?;
    limits.cpu_quota = setting("cpu_quota")?;
    limits.cpu_shares = setting("cpu_shares")?;
    limits.memory_reservation = setting("mem_reservation")?;
    if let Some(value) = s.pointer("/deploy/resources/reservations/memory") {
        let value = scalar(value)?;
        if limits
            .memory_reservation
            .as_ref()
            .is_some_and(|other| *other != value)
        {
            return Err("Conflicting memory reservations".into());
        }
        limits.memory_reservation = Some(value);
    }
    limits.shm_size = setting("shm_size")?;
    limits.oom_score_adj = setting("oom_score_adj")?;
    if let Some(resources) = s.pointer("/deploy/resources") {
        keys(resources, &["limits", "reservations"])?;
        if let Some(reservations) = resources.get("reservations") {
            keys(reservations, &["memory"])?;
        }
    }
    for key in ["init", "tty", "stdin_open"] {
        if let Some(v) = s.get(key)
            && v.as_bool().ok_or("Expected a boolean Compose option")?
        {
            return Err(format!(
                "Compose {key} is unsupported for detached applications"
            ));
        }
    }
    service.read_only = flag(s, "read_only")?;
    let list = |key: &str| match s[key].as_str() {
        Some(v) => Ok(vec![v.to_owned()]),
        None => words(&s[key]),
    };
    service.dns_options = list("dns_opt")?;
    service.dns_search = list("dns_search")?;
    service.cap_drop = list("cap_drop")?;
    for value in list("tmpfs")? {
        service.mounts.push(tmpfs(&value)?);
    }
    if let Some(map) = s["extra_hosts"].as_object() {
        for (host, ip) in map {
            service.extra_hosts.push(format!("{host}:{}", text(ip)?));
        }
    } else {
        for value in array(&s["extra_hosts"])? {
            service.extra_hosts.push(text(value)?.replacen('=', ":", 1));
        }
    }
    if let Some(value) = s.get("stop_grace_period") {
        let duration = parse_duration(value, "stop_grace_period")?;
        // The runtime accepts whole seconds and uses Go's signed nanosecond duration.
        let seconds = duration.as_nanos().div_ceil(1_000_000_000);
        if seconds > i64::MAX as u128 / 1_000_000_000 {
            return Err("Compose stop_grace_period exceeds the runtime duration range".into());
        }
        service.stop_timeout = Some(seconds as u64);
    }
    if let Some(health) = s.get("healthcheck") {
        keys(
            health,
            &[
                "test",
                "disable",
                "interval",
                "timeout",
                "retries",
                "start_period",
            ],
        )?;
        for field in ["interval", "timeout", "start_period"] {
            if let Some(value) = health.get(field) {
                parse_duration(value, field)?;
            }
        }
        if let Some(retries) = health.get("retries")
            && !scalar(retries)?.parse::<u32>().is_ok_and(|v| v > 0)
        {
            return Err("invalid healthcheck retries".into());
        }
        let test = &health["test"];
        if flag(health, "disable")? || test[0] == "NONE" {
            service.health.disabled = true;
        } else {
            let shell = |cmd: &str| vec!["/bin/sh".into(), "-c".into(), cmd.into()];
            service.health.command = if let Some(cmd) = test.as_str() {
                Some(shell(cmd))
            } else if !test.is_null() {
                Some(match array(test)?.split_first() {
                    Some((kind, values)) if kind == "CMD" && !values.is_empty() => values
                        .iter()
                        .map(|v| text(v).map(str::to_owned))
                        .collect::<Result<_>>()?,
                    Some((kind, [cmd])) if kind == "CMD-SHELL" => shell(text(cmd)?),
                    _ => return Err("Invalid Compose health check".into()),
                })
            } else {
                None
            };
            let setting = |key: &str| health.get(key).map(scalar).transpose();
            service.health.interval = setting("interval")?;
            service.health.timeout = setting("timeout")?;
            service.health.retries = setting("retries")?;
            service.health.start_period = setting("start_period")?;
        }
    }
    if let Some(log) = s.get("logging") {
        keys(log, &["driver", "options"])?;
        service.disable_logs = match log["driver"].as_str().unwrap_or("json-file") {
            "json-file" | "local" => false,
            "none" => true,
            _ => return Err("Unsupported logging driver".into()),
        };
        service.log_bytes = None;
        if let Some(options) = log.get("options") {
            keys(options, &["max-size"])?;
            if let Some(size) = options.get("max-size") {
                let bytes = log_bytes(&scalar(size)?)?;
                if bytes > 64 * 1024 * 1024 {
                    return Err("log size exceeds 64 MiB".into());
                }
                service.log_bytes = Some(bytes);
            }
        }
    }
    Ok(())
}
