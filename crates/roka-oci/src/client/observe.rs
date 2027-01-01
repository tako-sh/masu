use super::{Request, call, connect, error, protocol};
use crate::{
    observe::{Condition, Event, EventKind, ResourceStats, TaskHealth, TaskState},
    probe::HttpProbe,
};
use std::{collections::BTreeMap, time::Duration};
use tokio::{net::UnixStream, sync::mpsc, time::Instant};

/// Current process and command health, keyed by exact task ID.
pub async fn health(id: &str) -> Result<TaskHealth, String> {
    let status: TaskHealth = call(Request::Health(id.into())).await?;
    if status.id != id {
        return Err("unexpected health task ID".into());
    }
    Ok(status)
}

/// Request one bounded probe of a running task's published endpoint.
pub async fn probe_http(id: &str, host_port: u16, probe: HttpProbe) -> Result<bool, String> {
    call(Request::ProbeHttp {
        id: id.into(),
        host_port,
        probe: Box::new(probe),
    })
    .await
}

/// Read cumulative counters for exact task IDs. Missing, stopped, or racing
/// tasks are omitted. A missing metric is never reported as a measured zero.
pub async fn stats(ids: &[String]) -> Result<BTreeMap<String, ResourceStats>, String> {
    let mut result = BTreeMap::new();
    for chunk in ids.chunks(4096) {
        let samples: BTreeMap<String, ResourceStats> = call(Request::Stats(chunk.to_vec())).await?;
        result.extend(samples);
    }
    Ok(result)
}

/// A live, bounded stream. Removal ends it. On loss or lag, subscribe again
/// and treat the new snapshot as a fresh observation, not proof of continuity.
pub struct Watch {
    current: TaskHealth,
    events: mpsc::Receiver<Result<Event, String>>,
}

pub async fn watch(id: &str) -> Result<Watch, String> {
    tokio::time::timeout(Duration::from_secs(5), async {
        let socket = connect(&Request::Watch(id.into())).await.map_err(error)?;
        Watch::open(id, socket).await
    })
    .await
    .map_err(|_| "timed out subscribing to task")?
}

impl Watch {
    async fn open(id: &str, mut socket: UnixStream) -> Result<Self, String> {
        let first = protocol::receive::<Result<Event, String>>(&mut socket)
            .await
            .map_err(error)??;
        if first.kind != EventKind::Snapshot || first.status.id != id {
            return Err("invalid task snapshot".into());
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
                let next = frame.map_err(error).and_then(|reply| {
                    let event = reply?;
                    if event.status.id != id || event.kind == EventKind::Snapshot {
                        return Err("unexpected task event".into());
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
            current: first.status,
            events,
        })
    }

    /// Snapshot at subscription, then the last event consumed by this caller.
    pub fn current(&self) -> &TaskHealth {
        &self.current
    }

    pub async fn next_event(&mut self) -> Result<Option<Event>, String> {
        if self.current.state == TaskState::Removed {
            return Ok(None);
        }
        let event = self
            .events
            .recv()
            .await
            .ok_or("task event stream closed")??;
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
    ) -> Result<TaskHealth, String> {
        tokio::time::timeout(timeout, self.wait_until(condition, stable_for))
            .await
            .map_err(|_| "timed out waiting for readiness")?
    }

    /// Wait without a per-task timeout, retaining the subscription for further
    /// observation. Callers coordinating several tasks can use a shared deadline.
    pub async fn wait_until(
        &mut self,
        condition: Condition,
        stable_for: Duration,
    ) -> Result<TaskHealth, String> {
        let mut process = None;
        let mut deadline = None;
        loop {
            if self.current.state == TaskState::Running {
                let initial = process.get_or_insert_with(|| self.current.clone());
                if !initial.same_process(&self.current) {
                    return Err("task restarted while waiting for readiness".into());
                }
            }
            let event = if condition.satisfied(&self.current)? {
                if stable_for.is_zero() {
                    return Ok(self.current.clone());
                }
                let end = match deadline {
                    Some(end) => end,
                    None => {
                        let end = Instant::now()
                            .checked_add(stable_for)
                            .ok_or("invalid stability duration")?;
                        deadline = Some(end);
                        end
                    }
                };
                tokio::select! {
                    biased;
                    change = self.next_event() => change?,
                    _ = tokio::time::sleep_until(end) => {
                        let latest = health(&self.current.id).await?;
                        if !latest.same_process(&self.current) {
                            return Err("task restarted during stability window".into());
                        }
                        if condition.satisfied(&latest)? {
                            return Ok(latest);
                        }
                        return Err("task lost readiness".into());
                    }
                }
            } else {
                self.next_event().await?
            };
            match event.ok_or("task removed")?.kind {
                EventKind::StartFailed => return Err("task failed to start".into()),
                EventKind::Restarting if process.is_some() => {
                    return Err("task restarted while waiting for readiness".into());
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
) -> Result<TaskHealth, String> {
    tokio::time::timeout(timeout, async {
        watch(id)
            .await?
            .wait_for(condition, stable_for, timeout)
            .await
    })
    .await
    .map_err(|_| "timed out waiting for readiness")?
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
        Watch::open("task", client).await.unwrap()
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
            assert!(!error.contains("timed out"), "{error}");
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
        assert_eq!(err, "task failed to start");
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
