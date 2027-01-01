//! Samples are taken by the supervisor, which knows the actual task identity.
use super::*;
use crate::observe::ResourceStats;
use std::collections::BTreeMap;

fn scope(membership: &str, id: &str) -> Option<PathBuf> {
    let group = membership.lines().find_map(|s| s.strip_prefix("0::/"))?;
    let expected = format!("roka-{id}.scope");
    let mut path = PathBuf::from("/sys/fs/cgroup");
    for part in group.split('/') {
        if matches!(part, "" | "." | "..") {
            return None;
        }
        path.push(part);
        if part == expected {
            return Some(path);
        }
    }
    None
}

fn counter(text: &str, name: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        line.strip_prefix(name)?
            .strip_prefix(' ')?
            .trim()
            .parse()
            .ok()
    })
}

fn io_bytes(text: &str, key: &str) -> Option<u64> {
    text.lines().try_fold(0u64, |sum, line| {
        let mut fields = line.split_whitespace();
        let (major, minor) = fields.next()?.split_once(':')?;
        major.parse::<u32>().ok()?;
        minor.parse::<u32>().ok()?;
        // Linux can print just the device and optional policy fields for
        // idle disks. A partial set of I/O counters is still unavailable.
        let mut idle = true;
        for field in fields {
            let (name, value) = field.split_once('=')?;
            if name == key {
                return sum.checked_add(value.parse().ok()?);
            }
            if matches!(name, "rbytes" | "wbytes" | "rios" | "wios") {
                idle = false;
            }
        }
        idle.then_some(sum)
    })
}

fn network(text: &str) -> Option<(u64, u64)> {
    let mut lines = text.lines();
    lines.next()?.contains("Receive").then_some(())?;
    lines.next()?;
    lines.try_fold((0u64, 0u64), |(rx, tx), line| {
        let (device, rest) = line.rsplit_once(':')?;
        if device.trim() == "lo" {
            return Some((rx, tx));
        }
        let mut fields = rest.split_whitespace();
        Some((
            rx.checked_add(fields.next()?.parse().ok()?)?,
            tx.checked_add(fields.nth(7)?.parse().ok()?)?,
        ))
    })
}

// The private namespace survives a restart. Take the snapshot before
// launching the replacement, including traffic during its initialization.
// setns affects only this short-lived thread, never a runtime worker.
pub(super) fn network_baseline(namespace: &Path) -> Option<(u64, u64)> {
    use rustix::thread::{LinkNameSpaceType, move_into_link_name_space};
    use std::os::fd::AsFd;
    let net = fs::File::open(namespace).ok()?;
    if net.metadata().ok()?.ino() == fs::metadata("/proc/self/ns/net").ok()?.ino() {
        return None;
    }
    std::thread::Builder::new()
        .spawn(move || {
            move_into_link_name_space(net.as_fd(), Some(LinkNameSpaceType::Network)).ok()?;
            network(&fs::read_to_string("/proc/thread-self/net/dev").ok()?)
        })
        .ok()?
        .join()
        .ok()?
}

fn network_since(
    total: (u64, u64),
    restarts: u64,
    baseline: Option<(u64, u64)>,
) -> Option<(u64, u64)> {
    // A fresh lease starts at zero. If a restart snapshot was unavailable
    // (including an old journal), never attribute prior traffic to this run.
    let (rx, tx) = if restarts == 0 { (0, 0) } else { baseline? };
    Some((total.0.checked_sub(rx)?, total.1.checked_sub(tx)?))
}

fn counters(path: &Path) -> ResourceStats {
    let read = |file: &str| fs::read_to_string(path.join(file)).ok();
    let value = |file| read(file)?.trim().parse().ok();
    let io = read("io.stat");
    let now = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    ResourceStats {
        sampled_at_micros: now.tv_sec as u64 * 1_000_000 + now.tv_nsec as u64 / 1000,
        cpu_usage_micros: read("cpu.stat").and_then(|v| counter(&v, "usage_usec")),
        memory_bytes: value("memory.current"),
        memory_limit_bytes: value("memory.max"),
        oom_kills: read("memory.events").and_then(|v| counter(&v, "oom_kill")),
        pids: value("pids.current"),
        read_bytes: io.as_ref().and_then(|v| io_bytes(v, "rbytes")),
        write_bytes: io.as_ref().and_then(|v| io_bytes(v, "wbytes")),
        ..Default::default()
    }
}

fn sample(item: &Instance) -> Option<ResourceStats> {
    let version = *item.lifecycle.borrow();
    let before = item.task.inspect();
    if !before.running || before.pid == 0 {
        return None;
    }
    let proc = PathBuf::from(format!("/proc/{}", before.pid));
    let group = || scope(&fs::read_to_string(proc.join("cgroup")).ok()?, &item.id);
    let path = group()?;
    let mut stats = counters(&path);
    let (restarts, baseline) = {
        let state = item.monitor.lock().unwrap();
        (state.restarts, state.network_baseline)
    };
    // Never return the supervisor's own shared network counters.
    if let (Ok(own), Ok(peer)) = (
        fs::metadata("/proc/self/ns/net"),
        fs::metadata(proc.join("ns/net")),
    ) && own.ino() != peer.ino()
        && let Ok(text) = fs::read_to_string(proc.join("net/dev"))
        && let Some((rx, tx)) = network(&text).and_then(|n| network_since(n, restarts, baseline))
    {
        stats.rx_bytes = Some(rx);
        stats.tx_bytes = Some(tx);
    }
    if group()? != path {
        return None;
    }
    stats.started_at = before.started_at;
    stats.restart_count = restarts;
    let after = item.task.inspect();
    (after.running
        && before.pid == after.pid
        && before.started_at == after.started_at
        && version == *item.lifecycle.borrow())
    .then_some(stats)
}

impl Runtime {
    pub(super) async fn stats(&self, ids: Vec<String>) -> Reply {
        if ids.len() > 4096 {
            return Err("too many tasks in stats request".into());
        }
        let tasks: BTreeMap<_, _> = {
            let inv = self.inventory.lock().unwrap();
            ids.into_iter()
                .filter(|id| !inv.quarantine.contains(id))
                .filter_map(|id| Some((id.clone(), inv.tasks.get(&id)?.clone())))
                .collect()
        };
        let stats = tokio::task::spawn_blocking(move || {
            tasks
                .into_iter()
                .filter_map(|(id, item)| Some((id, sample(&item)?)))
                .collect::<BTreeMap<_, _>>()
        })
        .await
        .map_err(|_| "could not sample tasks")?;
        Ok(json!(stats))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_exact_task_scope_matches() {
        assert_eq!(
            scope("0::/user.slice/roka-a.scope/task", "a"),
            Some("/sys/fs/cgroup/user.slice/roka-a.scope".into())
        );
        for bad in [
            "0::/roka-ab.scope",
            "0::/../roka-a.scope",
            "0::/roka-a.scope.old",
            "1:cpu:/roka-a.scope",
        ] {
            assert_eq!(scope(bad, "a"), None);
        }
    }

    #[test]
    fn restarted_network_counts_only_new_traffic() {
        let before = (120, 300);
        assert_eq!(network_since(before, 0, None), Some(before));
        assert_eq!(network_since(before, 1, Some(before)), Some((0, 0)));
        assert_eq!(network_since((121, 305), 2, Some(before)), Some((1, 5)));
        assert_eq!(network_since(before, 1, None), None);
        assert_eq!(network_since((119, 305), 2, Some(before)), None);
        assert_eq!(network_baseline(Path::new("/proc/self/ns/net")), None);
    }

    #[test]
    fn idle_devices_do_not_hide_traffic_on_other_disks() {
        let idle = "259:0 \n8:1 cost.usage=0\n";
        assert_eq!(io_bytes(idle, "wbytes"), Some(0));
        let mixed = format!("{idle}8:0 rbytes=100 wbytes=524288\n");
        assert_eq!(io_bytes(&mixed, "wbytes"), Some(524288));
        assert_eq!(io_bytes(&mixed, "rbytes"), Some(100));
        assert_eq!(io_bytes("8:0 rbytes=100", "wbytes"), None);
        assert_eq!(io_bytes("8:0 wbytes=unknown", "wbytes"), None);
        assert_eq!(io_bytes("bad", "wbytes"), None);
        assert_eq!(
            io_bytes("8:0 wbytes=18446744073709551615\n8:1 wbytes=1", "wbytes"),
            None
        );
    }

    #[test]
    fn partial_counters_and_multi_device_totals() {
        let root = tempfile::tempdir().unwrap();
        let p = root.path();
        assert_eq!(counters(p).write_bytes, None);
        fs::write(p.join("io.stat"), "").unwrap();
        assert_eq!(counters(p).write_bytes, Some(0));
        fs::write(p.join("io.stat"), "1:0 rbytes=2").unwrap();
        assert_eq!(counters(p).write_bytes, None);
        fs::write(p.join("cpu.stat"), "usage_usec 7000\nuser_usec 2000\n").unwrap();
        fs::write(p.join("memory.current"), "1234\n").unwrap();
        fs::write(p.join("memory.max"), "max").unwrap();
        fs::write(p.join("memory.events"), "oom 3\noom_kill 2\n").unwrap();
        fs::write(
            p.join("io.stat"),
            "1:0 rbytes=9 wbytes=10\n2:1 wbytes=50 rbytes=40\n",
        )
        .unwrap();
        let s = counters(p);
        assert_eq!(s.cpu_usage_micros, Some(7000));
        assert_eq!(s.memory_bytes, Some(1234));
        assert_eq!(s.memory_limit_bytes, None);
        assert_eq!(s.oom_kills, Some(2));
        assert_eq!((s.read_bytes, s.write_bytes), (Some(49), Some(60)));
        assert!(s.pids.is_none());
        assert_eq!(
            network(
                "Inter-| Receive | Transmit\nbytes\n lo: 1 2\neth0: 11 0 0 0 0 0 0 0 30\neth1: 9 0 0 0 0 0 0 0 10\n"
            ),
            Some((20, 40))
        );
    }
}
