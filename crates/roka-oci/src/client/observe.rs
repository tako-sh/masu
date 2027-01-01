use super::{Instance, InstanceError, Request, call_at, connect_at, protocol, run_dir};
use crate::{
    observe::{Condition, Event, EventKind, ResourceStats, TaskHealth, TaskState},
    probe::HttpProbe,
};
use InstanceError::{ConditionFailed, ObservationLost, Rejected, Unavailable};
use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{net::UnixStream, sync::mpsc, time::Instant};

/// Current process and command health, keyed by exact task ID.
pub async fn health(id: &str) -> Result<TaskHealth, InstanceError> {
    health_at(&run_dir().join("control.sock"), id).await
}

async fn health_at(socket: &Path, id: &str) -> Result<TaskHealth, InstanceError> {
    let status: TaskHealth = call_at(socket, Request::Health(id.into())).await?;
    if status.id != id {
        return Err(ObservationLost("unexpected health task ID"));
    }
    Ok(status)
}

/// Ask the runtime to connect to the container behind a published listener.
pub async fn probe_tcp(id: &str, host_port: u16) -> Result<bool, InstanceError> {
    probe_at(&run_dir().join("control.sock"), id, host_port, None).await
}

/// Request one bounded probe of a running task's published endpoint.
pub async fn probe_http(id: &str, host_port: u16, probe: HttpProbe) -> Result<bool, InstanceError> {
    probe_at(&run_dir().join("control.sock"), id, host_port, Some(probe)).await
}

async fn probe_at(
    socket: &Path,
    id: &str,
    host_port: u16,
    probe: Option<HttpProbe>,
) -> Result<bool, InstanceError> {
    let request = match probe {
        Some(probe) => Request::ProbeHttp {
            id: id.into(),
            host_port,
            probe: Box::new(probe),
        },
        None => Request::ProbeTcp {
            id: id.into(),
            host_port,
        },
    };
    call_at(socket, request).await
}

/// Read cumulative counters for exact task IDs. Missing, stopped, or racing
/// tasks are omitted. A missing metric is never reported as a measured zero.
pub async fn stats(
    ids: &[impl AsRef<str>],
) -> Result<BTreeMap<String, ResourceStats>, InstanceError> {
    stats_at(&run_dir().join("control.sock"), ids).await
}

async fn stats_at(
    socket: &Path,
    ids: &[impl AsRef<str>],
) -> Result<BTreeMap<String, ResourceStats>, InstanceError> {
    let mut result = BTreeMap::new();
    for chunk in ids.chunks(4096) {
        let samples: BTreeMap<String, ResourceStats> = call_at(
            socket,
            Request::Stats(chunk.iter().map(|s| s.as_ref().to_owned()).collect()),
        )
        .await?;
        result.extend(samples);
    }
    Ok(result)
}

/// A live, bounded stream. Removal ends it. On loss or lag, subscribe again
/// and treat the new snapshot as a fresh observation, not proof of continuity.
pub struct Watch {
    path: PathBuf,
    current: TaskHealth,
    events: mpsc::Receiver<Result<Event, InstanceError>>,
}

/// Subscribe to an exact task ID, starting with its current snapshot.
pub async fn watch(id: &str) -> Result<Watch, InstanceError> {
    watch_at(&run_dir().join("control.sock"), id).await
}

async fn watch_at(path: &Path, id: &str) -> Result<Watch, InstanceError> {
    tokio::time::timeout(Duration::from_secs(5), async {
        let socket = connect_at(path, &Request::Watch(id.into()))
            .await
            .map_err(Unavailable)?;
        Watch::open(path, id, socket).await
    })
    .await
    .map_err(|_| Unavailable(io::ErrorKind::TimedOut.into()))?
}

impl Watch {
    async fn open(path: &Path, id: &str, mut socket: UnixStream) -> Result<Self, InstanceError> {
        let first = protocol::receive::<Result<Event, String>>(&mut socket)
            .await
            .map_err(Unavailable)?
            .map_err(Rejected)?;
        if first.kind != EventKind::Snapshot || first.status.id != id {
            return Err(ObservationLost("invalid task snapshot"));
        }
        let (tx, events) = mpsc::channel(16);
        let id = id.to_owned();
        // Keep frame decoding cancellation-safe for callers using select!.
        tokio::spawn(async move {
            loop {
                let frame = tokio::select! {
                    _ = tx.closed() => return,
                    value = protocol::receive::<Result<Event, String>>(&mut socket) => value,
                };
                let next = frame.map_err(Unavailable).and_then(|reply| {
                    let event = reply.map_err(Rejected)?;
                    if event.status.id != id || event.kind == EventKind::Snapshot {
                        return Err(ObservationLost("unexpected task event"));
                    }
                    Ok(event)
                });
                let finished = matches!(
                    &next,
                    Err(_)
                        | Ok(Event {
                            kind: EventKind::Removed,
                            ..
                        })
                );
                if tx.send(next).await.is_err() || finished {
                    return;
                }
            }
        });
        Ok(Self {
            path: path.to_owned(),
            current: first.status,
            events,
        })
    }

    /// Snapshot at subscription, then the last event consumed by this caller.
    pub fn current(&self) -> &TaskHealth {
        &self.current
    }

    pub async fn next_event(&mut self) -> Result<Option<Event>, InstanceError> {
        if self.current.state == TaskState::Removed {
            return Ok(None);
        }
        let event = self
            .events
            .recv()
            .await
            .ok_or(ObservationLost("task event stream closed"))??;
        self.current = event.status.clone();
        Ok(Some(event))
    }

    /// Require a continuous condition on the same process. A restart, stream
    /// gap, or removal invalidates the observation even during the monitor window.
    pub async fn wait_for(
        mut self,
        condition: Condition,
        stable_for: Duration,
        timeout: Duration,
    ) -> Result<TaskHealth, InstanceError> {
        tokio::time::timeout(timeout, self.wait_until(condition, stable_for))
            .await
            .map_err(|_| Unavailable(io::ErrorKind::TimedOut.into()))?
    }

    /// Wait without a per-task timeout, retaining the subscription for further
    /// observation. Callers coordinating several tasks can use a shared deadline.
    pub async fn wait_until(
        &mut self,
        condition: Condition,
        stable_for: Duration,
    ) -> Result<TaskHealth, InstanceError> {
        let mut process = None;
        let mut deadline = None;
        loop {
            if self.current.state == TaskState::Running {
                process.get_or_insert_with(|| self.current.clone());
            }
            if process
                .as_ref()
                .is_some_and(|first| !first.same_process(&self.current))
            {
                return Err(ObservationLost(
                    "task restarted while waiting for readiness",
                ));
            }
            let event = if condition
                .satisfied(&self.current)
                .map_err(ConditionFailed)?
            {
                if stable_for.is_zero() {
                    return Ok(self.current.clone());
                }
                let end = match deadline {
                    Some(end) => end,
                    None => {
                        let end = Instant::now().checked_add(stable_for).ok_or_else(|| {
                            InstanceError::InvalidInput("invalid stability duration".into())
                        })?;
                        deadline = Some(end);
                        end
                    }
                };
                tokio::select! {
                    biased;
                    change = self.next_event() => change?,
                    _ = tokio::time::sleep_until(end) => {
                        let latest = health_at(&self.path, &self.current.id).await?;
                        if !latest.same_process(&self.current) {
                            return Err(ObservationLost("task restarted during stability window"));
                        }
                        if condition.satisfied(&latest).map_err(ConditionFailed)? {
                            return Ok(latest);
                        }
                        return Err(ObservationLost("task lost readiness"));
                    }
                }
            } else {
                self.next_event().await?
            };
            match event.ok_or(ObservationLost("task removed"))?.kind {
                EventKind::StartFailed => return Err(ObservationLost("task failed to start")),
                EventKind::Restarting if process.is_some() => {
                    return Err(ObservationLost(
                        "task restarted while waiting for readiness",
                    ));
                }
                _ => {}
            }
        }
    }
}

/// Wait for launch, a configured health check, default readiness, or job success.
pub async fn wait_ready(
    id: &str,
    condition: Condition,
    stable_for: Duration,
    timeout: Duration,
) -> Result<TaskHealth, InstanceError> {
    wait_ready_at(
        &run_dir().join("control.sock"),
        id,
        condition,
        stable_for,
        timeout,
    )
    .await
}

async fn wait_ready_at(
    path: &Path,
    id: &str,
    condition: Condition,
    stable_for: Duration,
    timeout: Duration,
) -> Result<TaskHealth, InstanceError> {
    tokio::time::timeout(timeout, async {
        watch_at(path, id)
            .await?
            .wait_until(condition, stable_for)
            .await
    })
    .await
    .map_err(|_| Unavailable(io::ErrorKind::TimedOut.into()))?
}

impl Instance {
    /// Read the current process and health status for an exact task ID.
    pub async fn health(&self, id: &str) -> Result<TaskHealth, InstanceError> {
        health_at(&self.socket, id).await
    }

    /// Subscribe to this supervisor's snapshot and subsequent lifecycle events.
    pub async fn watch(&self, id: &str) -> Result<Watch, InstanceError> {
        watch_at(&self.socket, id).await
    }

    /// Wait for a continuous readiness condition on this supervisor.
    pub async fn wait_ready(
        &self,
        id: &str,
        condition: Condition,
        stable_for: Duration,
        timeout: Duration,
    ) -> Result<TaskHealth, InstanceError> {
        wait_ready_at(&self.socket, id, condition, stable_for, timeout).await
    }

    /// Read resource counters for running tasks on this supervisor.
    pub async fn stats(
        &self,
        ids: &[impl AsRef<str>],
    ) -> Result<BTreeMap<String, ResourceStats>, InstanceError> {
        stats_at(&self.socket, ids).await
    }

    /// Connect once to the container behind a published listener.
    pub async fn probe_tcp(&self, id: &str, host_port: u16) -> Result<bool, InstanceError> {
        probe_at(&self.socket, id, host_port, None).await
    }

    /// Request one bounded HTTP probe through this supervisor.
    pub async fn probe_http(
        &self,
        id: &str,
        host_port: u16,
        probe: HttpProbe,
    ) -> Result<bool, InstanceError> {
        probe_at(&self.socket, id, host_port, Some(probe)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observe::Health;

    fn event(kind: EventKind, state: TaskState, health: Health) -> Event {
        Event {
            kind,
            status: TaskHealth {
                id: "task".into(),
                state,
                health,
                started_at: 1000,
                restart_count: 0,
                exit_code: None,
            },
        }
    }

    async fn stream(changes: Vec<Event>) -> Watch {
        let (client, mut server) = UnixStream::pair().unwrap();
        for change in changes {
            protocol::send(&mut server, &Ok::<_, String>(change))
                .await
                .unwrap();
        }
        Watch::open(Path::new("/unused"), "task", client)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn starting_then_healthy_is_ready() {
        let ready = event(
            EventKind::HealthChanged,
            TaskState::Running,
            Health::Healthy,
        );
        let watch = stream(vec![
            event(EventKind::Snapshot, TaskState::Running, Health::Starting),
            ready.clone(),
        ])
        .await;
        assert!(!watch.current().ready());
        let status = watch
            .wait_for(Condition::Healthy, Duration::ZERO, Duration::from_secs(1))
            .await
            .unwrap();
        assert_eq!(status, ready.status);
    }

    #[tokio::test]
    async fn loss_or_restart_invalidates_a_stability_window() {
        let first = event(EventKind::Snapshot, TaskState::Running, Health::Healthy);
        for followup in [
            None,
            Some(event(
                EventKind::Restarting,
                TaskState::Restarting,
                Health::Starting,
            )),
            Some(event(
                EventKind::HealthChanged,
                TaskState::Running,
                Health::Unhealthy,
            )),
            Some(event(
                EventKind::Stopping,
                TaskState::Stopping,
                Health::Healthy,
            )),
        ] {
            let watch = stream(std::iter::once(first.clone()).chain(followup).collect()).await;
            let error = watch
                .wait_for(
                    Condition::Ready,
                    Duration::from_secs(1),
                    Duration::from_secs(2),
                )
                .await
                .unwrap_err();
            assert!(
                !matches!(error, Unavailable(ref e) if e.kind() == io::ErrorKind::TimedOut),
                "{error}"
            );
        }
    }

    #[tokio::test]
    async fn removal_is_terminal_and_other_tasks_cannot_satisfy_a_watch() {
        let first = event(
            EventKind::Snapshot,
            TaskState::Created,
            Health::Unconfigured,
        );
        let removed = event(EventKind::Removed, TaskState::Removed, Health::Unconfigured);
        let mut watch = stream(vec![first.clone(), removed.clone()]).await;
        assert_eq!(watch.next_event().await.unwrap(), Some(removed));
        assert_eq!(watch.next_event().await.unwrap(), None);

        let mut wrong = event(EventKind::Started, TaskState::Running, Health::Healthy);
        wrong.status.id = "replacement".into();
        assert!(stream(vec![first, wrong]).await.next_event().await.is_err());
    }

    #[tokio::test]
    async fn failed_launch_is_reported_immediately() {
        let first = event(
            EventKind::Snapshot,
            TaskState::Created,
            Health::Unconfigured,
        );
        let failed = event(
            EventKind::StartFailed,
            TaskState::Created,
            Health::Unconfigured,
        );
        let err = stream(vec![first, failed])
            .await
            .wait_for(Condition::Started, Duration::ZERO, Duration::from_secs(1))
            .await
            .unwrap_err();
        assert!(matches!(err, ObservationLost("task failed to start")));
    }

    #[test]
    fn checks_and_completed_jobs_have_distinct_requirements() {
        let mut status = event(
            EventKind::Snapshot,
            TaskState::Running,
            Health::Unconfigured,
        )
        .status;
        assert_eq!(Condition::Ready.satisfied(&status), Ok(true));
        assert!(Condition::Healthy.satisfied(&status).is_err());
        assert_eq!(Condition::Completed.satisfied(&status), Ok(false));
        status.health = Health::Starting;
        assert_eq!(Condition::Started.satisfied(&status), Ok(true));
        assert_eq!(Condition::Ready.satisfied(&status), Ok(false));
        status.state = TaskState::Exited;
        status.exit_code = Some(0);
        assert_eq!(Condition::Completed.satisfied(&status), Ok(true));
        assert!(Condition::Ready.satisfied(&status).is_err());
        status.exit_code = Some(1);
        assert!(Condition::Completed.satisfied(&status).is_err());
    }
}
