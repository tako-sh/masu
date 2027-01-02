//! Runtime observations for a single task or a group of exact task IDs.
//! Use the methods on [`crate::client::Instance`] for a specific supervisor.
//! Its watches keep using the same socket throughout a stability window.
//!
//! The [Rust client](crate::client) uses the supervisor socket directly.
//! Use a full task ID to keep tracking the same container when names are reused.
//! `client::health` reads the command health check. `client::probe_tcp` and
//! `client::probe_http` test the target behind a published port once. HTTP probes
//! support HEAD or GET, status policies and an optional echoed request header.
//! Roka keeps these requests out of task records and events.
//!
//! Roka normally schedules the first command check within one second. An image
//! can specify its own start interval during its start period. Early successes
//! count immediately. While starting, failures only count when the probe began
//! after both the first regular interval and the start period. After success,
//! checks use the regular interval. Allow time for app startup, probe execution
//! and any retries when setting a wait deadline.
//!
//! `client::watch` returns the snapshot and a bounded stream of changes. Removal
//! ends the stream. A lost connection or a slow consumer can cause a gap. Subscribe
//! again for a fresh snapshot. `wait_for` can require a stable interval and fails
//! on a gap or restart. `Ready` accepts running tasks without checks, `Healthy`
//! requires a passing check, and `Completed` requires a zero exit code.
//!
//! `client::stats` reports cumulative CPU time, block I/O, network bytes and OOM
//! kills, plus current memory, its limit and process count. Sample twice and use
//! `cpu_millis_since` to get average CPU use in millicores. One core is 1000.
//! Compare samples for the same task ID, start time and restart count. Block I/O
//! requires a delegated `io` controller. Network counts exclude loopback and reset
//! on restart, even when the container keeps its IP address. An unavailable
//! counter or restart baseline yields `None`, as does an unbounded memory limit. Stopped or missing
//! tasks are omitted. Use the matching client and supervisor together (protocol 4).
//! Snapshots and events omit environment variables, probe inputs and logs.
//!
//! ```no_run
//! use roka_oci::{client, observe::Condition, probe::HttpProbe};
//! use std::time::Duration;
//!
//! # async fn observe(id: &str, published_port: u16) -> Result<(), client::InstanceError> {
//! let status = client::wait_ready(
//!     id, Condition::Ready, Duration::from_secs(2), Duration::from_secs(60)
//! ).await?;
//! let listening = client::probe_http(id, published_port, HttpProbe::default()).await?;
//! let samples = client::stats(&[id]).await?;
//! let mut events = client::watch(id).await?;
//! println!("{:?}", events.current());
//! while let Some(event) = events.next_event().await? {
//!     println!("{:?}", event);
//! }
//! # Ok(())
//! # }
//! ```
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    Created,
    Running,
    Restarting,
    Stopping,
    Exited,
    Removed,
}

impl TaskState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Running => "running",
            Self::Restarting => "restarting",
            Self::Stopping => "stopping",
            Self::Exited => "exited",
            Self::Removed => "removed",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Health {
    #[default]
    Unconfigured,
    Starting,
    Healthy,
    Unhealthy,
}

impl Health {
    /// Value used in the existing inspect and list responses.
    pub fn as_inspect_str(self) -> &'static str {
        match self {
            Self::Unconfigured => "",
            Self::Starting => "starting",
            Self::Healthy => "healthy",
            Self::Unhealthy => "unhealthy",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskHealth {
    pub id: String,
    pub state: TaskState,
    pub health: Health,
    /// Unix seconds. Use the restart counter too when comparing processes.
    pub started_at: i64,
    pub restart_count: u64,
    pub exit_code: Option<i32>,
}

impl TaskHealth {
    /// Running and passing the configured check, if any.
    pub fn ready(&self) -> bool {
        self.state == TaskState::Running
            && matches!(self.health, Health::Healthy | Health::Unconfigured)
    }

    pub fn same_process(&self, other: &Self) -> bool {
        self.id == other.id
            && self.started_at == other.started_at
            && self.restart_count == other.restart_count
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    Snapshot,
    Started,
    HealthChanged,
    Restarting,
    Stopping,
    Exited,
    Removed,
    StartFailed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    pub kind: EventKind,
    pub status: TaskHealth,
}

/// An explicit Healthy condition requires a configured check. Ready also
/// accepts running tasks without a check. Completed is for one-shot jobs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Condition {
    Started,
    Healthy,
    Ready,
    Completed,
}

impl Condition {
    /// Check a snapshot. Pending conditions return false, terminal failures return an error.
    pub fn satisfied(self, status: &TaskHealth) -> Result<bool, String> {
        match status.state {
            TaskState::Removed | TaskState::Stopping => Err("task stopped or removed".into()),
            TaskState::Exited if self == Self::Completed && status.exit_code == Some(0) => Ok(true),
            TaskState::Exited => Err(format!(
                "task exited with code {}",
                status.exit_code.unwrap_or(-1)
            )),
            TaskState::Created | TaskState::Restarting => Ok(false),
            TaskState::Running => match self {
                Self::Started => Ok(true),
                Self::Completed => Ok(false),
                Self::Healthy if status.health == Health::Unconfigured => {
                    Err("task requires a healthcheck".into())
                }
                _ if status.health == Health::Unhealthy => Err("task is unhealthy".into()),
                _ => Ok(status.ready()),
            },
        }
    }
}

/// Counters cover one process lifetime. Block I/O measures device traffic.
/// Network totals exclude loopback and start over on each restart. Missing
/// kernel metrics and unavailable network baselines produce `None`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceStats {
    /// Unix seconds. Use the restart counter too when comparing processes.
    pub started_at: i64,
    pub restart_count: u64,
    /// Supervisor monotonic clock, for elapsed time on this boot only.
    pub sampled_at_micros: u64,
    pub cpu_usage_micros: Option<u64>,
    pub memory_bytes: Option<u64>,
    pub memory_limit_bytes: Option<u64>,
    pub oom_kills: Option<u64>,
    pub pids: Option<u64>,
    pub read_bytes: Option<u64>,
    pub write_bytes: Option<u64>,
    pub rx_bytes: Option<u64>,
    pub tx_bytes: Option<u64>,
}

impl ResourceStats {
    /// Average CPU in millicores between samples of the same task ID.
    pub fn cpu_millis_since(&self, before: &Self) -> Option<u64> {
        if self.started_at != before.started_at || self.restart_count != before.restart_count {
            return None;
        }
        let used = self
            .cpu_usage_micros?
            .checked_sub(before.cpu_usage_micros?)?;
        let elapsed = self
            .sampled_at_micros
            .checked_sub(before.sampled_at_micros)?;
        (u128::from(used) * 1000)
            .checked_div(u128::from(elapsed))?
            .try_into()
            .ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_rates_require_monotonic_samples_of_the_same_process() {
        let before = ResourceStats {
            cpu_usage_micros: Some(500),
            sampled_at_micros: 1000,
            ..Default::default()
        };
        let mut now = before.clone();
        assert_eq!(now.cpu_millis_since(&before), None);
        now.sampled_at_micros += 1000;
        assert_eq!(now.cpu_millis_since(&before), Some(0));
        now.cpu_usage_micros = Some(2000);
        assert_eq!(now.cpu_millis_since(&before), Some(1500));
        now.restart_count = 1;
        assert_eq!(now.cpu_millis_since(&before), None);
        now.restart_count = 0;
        now.cpu_usage_micros = Some(10);
        assert_eq!(now.cpu_millis_since(&before), None);
        now.cpu_usage_micros = None;
        assert_eq!(now.cpu_millis_since(&before), None);
    }
}
