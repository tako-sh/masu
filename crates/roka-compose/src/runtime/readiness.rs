//! A group is ready only while every selected replica meets its condition.
//! Keep all subscriptions open through the inventory read used for handoff.
use super::{Container, Plan, Result, client};
use roka_oci::observe::{Condition, EventKind, TaskHealth, TaskState};
use std::collections::BTreeMap;
use tokio::{sync::mpsc, task::JoinSet, time::Instant};

// Optional prerequisites get a chance to become ready before the required
// group is checked. Only a known task failure can be skipped. A broken
// watch, changed process or expired startup deadline still fails the launch.
pub(super) async fn optional_failure(
    ids: &[String],
    condition: Condition,
    deadline: Instant,
) -> Result<Option<String>> {
    if ids.is_empty() {
        return Ok(Some("no replicas".into()));
    }
    tokio::time::timeout_at(deadline, async {
        for id in ids {
            let mut watch = client::watch(id).await?;
            let initial = watch.current().clone();
            if let Err(error) = watch.wait_until(condition, std::time::Duration::ZERO).await {
                let status = watch.current();
                if initial.same_process(status)
                    && matches!(status.state, TaskState::Running | TaskState::Exited)
                    && let Err(reason) = condition.satisfied(status)
                {
                    return Ok(Some(reason));
                }
                return Err(error);
            }
        }
        Ok(None)
    })
    .await
    .map_err(|_| "timed out waiting for readiness")?
}

async fn observe(id: &str, condition: Condition, ready: mpsc::Sender<TaskHealth>) -> Result<()> {
    let mut watch = client::watch(id).await?;
    let first = watch
        .wait_until(condition, std::time::Duration::ZERO)
        .await?;
    ready
        .send(first.clone())
        .await
        .map_err(|_| "wait cancelled")?;
    while let Some(event) = watch.next_event().await? {
        if !first.same_process(&event.status)
            || matches!(
                event.kind,
                EventKind::Restarting | EventKind::Started | EventKind::StartFailed
            )
        {
            return Err("task restarted while waiting for readiness".into());
        }
        if !condition.satisfied(&event.status)? {
            return Err("task lost readiness".into());
        }
    }
    Err("task removed".into())
}

impl Plan {
    pub(super) async fn wait_group(
        &self,
        targets: &BTreeMap<&str, (&[String], Condition)>,
        deadline: Instant,
    ) -> Result<Vec<Container>> {
        let mut observers = JoinSet::new();
        let mut expected = BTreeMap::new();
        let (tx, mut rx) = mpsc::channel(32);
        for (&service, &(ids, condition)) in targets {
            for (index, id) in ids.iter().enumerate() {
                let slot = (service, index as u32 + 1);
                if expected.insert(slot, (id.as_str(), condition)).is_some() {
                    return Err(format!("duplicate replica for {service}"));
                }
                let service = service.to_owned();
                let id = id.clone();
                let sender = tx.clone();
                observers.spawn(async move {
                    observe(&id, condition, sender)
                        .await
                        .map_err(|e| format!("{service}: {e}"))
                });
            }
        }
        // Retain the original sender so an observer failure always reaches
        // the caller via join_next, with its service-specific diagnostic.
        let handoff = async {
            let mut snapshots = BTreeMap::new();
            for _ in 0..expected.len() {
                let status = rx.recv().await.ok_or("readiness channel closed")?;
                if snapshots.insert(status.id.clone(), status).is_some() {
                    return Err("duplicate task in readiness group".into());
                }
            }
            let tasks = self.ps().await?;
            for task in &tasks {
                let Some((&service, _)) = targets.get_key_value(task.service.as_str()) else {
                    continue;
                };
                let key = (service, task.number);
                let Some((id, condition)) = expected.remove(&key) else {
                    return Err(format!("unexpected replica {}", task.name));
                };
                let snapshot = &snapshots[id];
                if task.id != id
                    || task.started_at != Some(snapshot.started_at)
                    || task.restart_count != Some(snapshot.restart_count)
                    || task.state != snapshot.state.as_str()
                    || (condition == Condition::Completed && task.exit_code != 0)
                    || (matches!(condition, Condition::Healthy | Condition::Ready)
                        && task.health != snapshot.health.as_inspect_str())
                {
                    return Err(format!("{} changed while waiting for readiness", task.name));
                }
            }
            if let Some(((service, number), _)) = expected.first_key_value() {
                return Err(format!(
                    "{service} replica {number} disappeared during startup"
                ));
            }
            Ok(tasks)
        };
        // Dropping the set cancels every watcher on success, error or timeout.
        tokio::select! {
            biased;
            Some(result) = observers.join_next() => {
                result.map_err(|e| e.to_string())??;
                Err("readiness observer stopped".into())
            }
            _ = tokio::time::sleep_until(deadline) => Err("timed out waiting for readiness".into()),
            result = handoff => result,
        }
    }
}
