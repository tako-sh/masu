//! Read-only checks for the current Linux user's installation.
use std::env;
use std::fmt::Write;
use std::fs;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};

fn executable(path: &Path) -> bool {
    path.metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

fn tools() -> Result<String, String> {
    let paths = env::var_os("PATH").unwrap_or_default();
    let on_path = |name: &str| env::split_paths(&paths).any(|dir| executable(&dir.join(name)));
    let mut missing: Vec<_> = ["newuidmap", "newgidmap", "unshare", "slirp4netns"]
        .into_iter()
        .filter(|name| !on_path(name))
        .collect();
    // Debian omits sbin from a regular login's PATH. The systemd network
    // service uses these helpers and starts before the supervisor check.
    for name in ["ip", "nft"] {
        if !on_path(name) && !executable(&Path::new("/usr/sbin").join(name)) {
            missing.push(name);
        }
    }
    if !["/usr/local/libexec/roka/userns/bwrap", "/usr/bin/bwrap"]
        .iter()
        .any(|path| executable(Path::new(path)))
    {
        missing.push("bwrap");
    }
    if roka_oci::images::checked_skopeo().is_err() {
        missing.push("/usr/bin/skopeo");
    }
    if missing.is_empty() {
        Ok("ID mapping, network and image helpers found".into())
    } else {
        Err(format!(
            "Install or check the paths for {}",
            missing.join(", ")
        ))
    }
}

fn anchor() -> Result<PathBuf, String> {
    let path = roka_oci::run_dir().join("owner.pid");
    let pid = fs::read_to_string(path)
        .ok()
        .and_then(|value| value.trim().parse::<u32>().ok())
        .filter(|pid| *pid > 1)
        .ok_or("Start roka-runtime.service and check the anchor journal")?;
    Ok(Path::new("/proc").join(pid.to_string()))
}

// Check the mappings in use. Subordinate IDs can come from NSS as well as files.
fn has_subordinates(mapping: &str) -> bool {
    mapping.lines().any(|line| {
        let mut fields = line.split_whitespace().map(str::parse::<u32>);
        matches!((fields.next(), fields.next(), fields.next(), fields.next()),
            (Some(Ok(inner)), Some(Ok(outer)), Some(Ok(count)), None)
            if inner > 0 && outer > 0 && count > 0)
    })
}

fn maps(proc: &Path) -> Result<String, String> {
    for (name, source) in [("uid_map", "subuid"), ("gid_map", "subgid")] {
        if !fs::read_to_string(proc.join(name)).is_ok_and(|map| has_subordinates(&map)) {
            return Err(format!(
                "Check /etc/{source} or the subordinate ID provider and restart the anchor after stopping containers"
            ));
        }
    }
    Ok("Anchor has subordinate UIDs and GIDs".into())
}

fn delegated(cgroup: &str) -> Option<PathBuf> {
    let relative = cgroup
        .trim_end()
        .strip_prefix("0::/")?
        .strip_suffix("/driver")?;
    if relative
        .split('/')
        .any(|part| matches!(part, "" | "." | ".."))
    {
        return None;
    }
    Some(Path::new("/sys/fs/cgroup").join(relative))
}

fn controllers(proc: &Path) -> Result<String, String> {
    let required = ["cpu", "memory", "pids"];
    let enabled = fs::read_to_string(proc.join("cgroup"))
        .ok()
        .and_then(|s| delegated(&s))
        .and_then(|path| fs::read_to_string(path.join("cgroup.subtree_control")).ok())
        .ok_or("Check cgroup v2 and DelegateSubgroup=driver on roka-runtime-anchor.service")?;
    if !required
        .iter()
        .all(|name| enabled.split_whitespace().any(|item| item == *name))
    {
        return Err("Delegate cpu, memory and pids to the systemd user manager and anchor".into());
    }
    Ok("cpu, memory and pids enabled for task cgroups".into())
}

pub async fn check() -> (String, bool) {
    let mut text = format!(
        "Roka {} on Linux {}\n",
        env!("CARGO_PKG_VERSION"),
        env::consts::ARCH
    );
    let mut ready = true;
    let mut report = |name: &str, result: Result<String, String>| {
        let (status, detail) = match result {
            Ok(message) => ("ok", message),
            Err(message) => {
                ready = false;
                ("FAIL", message)
            }
        };
        writeln!(text, "{status:<5} {name:<12} {detail}").unwrap();
    };
    report("Tools", tools());
    report(
        "TUN",
        fs::metadata("/dev/net/tun")
            .ok()
            .filter(|m| m.file_type().is_char_device())
            .map(|_| "/dev/net/tun present".into())
            .ok_or_else(|| "Enable the TUN device at /dev/net/tun".into()),
    );
    report(
        "Unpack",
        roka_oci::images::checked_umoci()
            .map(|path| format!("umoci 0.6.0 at {path}"))
            .map_err(|e| {
                format!("Install umoci 0.6.0 in /usr/local/libexec/roka or /usr/bin ({e})")
            }),
    );
    match anchor() {
        Ok(proc) => {
            report("ID mapping", maps(&proc));
            report("Delegation", controllers(&proc));
        }
        Err(message) => report("Anchor", Err(message)),
    }
    report(
        "Supervisor",
        roka_oci::client::runtime_info().await.and_then(|info| {
            let version = format!(
                "roka-runtime {} with {}, protocol {}",
                info.version, info.backend, info.protocol
            );
            if info.quarantined.is_empty() {
                Ok(version)
            } else {
                Err(format!(
                    "{version}, {} quarantined task(s) ({}). Image and installation cleanup suspended. Check journalctl --user -u roka-runtime.service",
                    info.quarantined.len(), info.quarantined.join(", ")
                ))
            }
        }),
    );
    if let Err(reason) = roka_oci::network::check_bridge_helpers() {
        writeln!(text, "WARN  Bridges      {reason}. Named networks require these helpers. See the Linux installation guide for setup.").unwrap();
    }
    (text, ready)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_live_mappings_and_delegation() {
        assert!(!has_subordinates("0 1000 1\n"));
        assert!(has_subordinates("0 1000 1\n1 100000 65536\n"));
        assert!(!has_subordinates("1 100000 0"));
        assert_eq!(
            delegated("0::/user.slice/anchor.service/driver\n").unwrap(),
            Path::new("/sys/fs/cgroup/user.slice/anchor.service")
        );
        for input in [
            "0::/driver",
            "0::/unit",
            "0::/../unit/driver",
            "0:://unit/driver",
            "1:cpu:/unit/driver",
        ] {
            assert!(delegated(input).is_none());
        }
    }
}
