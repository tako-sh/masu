use super::*;
use crate::observe::{Event, TaskHealth};
use tokio::sync::broadcast;

impl Instance {
    fn event(&self, kind: EventKind, state: &monitor::State) -> Event {
        let status = self.task.inspect();
        let task_state = match kind {
            EventKind::Removed => TaskState::Removed,
            EventKind::Stopping => TaskState::Stopping,
            _ => task_state(&status, state.restarting),
        };
        Event {
            kind,
            status: TaskHealth {
                id: self.id.clone(),
                state: task_state,
                health: state.health,
                started_at: status.started_at,
                restart_count: state.restarts,
                exit_code: status.exit_code,
            },
        }
    }

    pub(super) fn status(&self) -> TaskHealth {
        self.event(EventKind::Snapshot, &self.monitor.lock().unwrap())
            .status
    }
    pub(super) fn emit(&self, kind: EventKind) {
        self.emit_locked(kind, &self.monitor.lock().unwrap());
    }

    pub(super) fn emit_locked(&self, kind: EventKind, state: &monitor::State) {
        if self.events.receiver_count() != 0 {
            let _ = self.events.send(self.event(kind, state));
        }
    }
}

impl Runtime {
    async fn subscribe(&self, id: &str) -> Result<(Event, broadcast::Receiver<Event>)> {
        let item = self.task(id)?;
        let _guard = item.control.lock().await;
        {
            let inv = self.inventory.lock().unwrap();
            if inv.quarantine.contains(id)
                || !inv.tasks.get(id).is_some_and(|t| Arc::ptr_eq(t, &item))
            {
                return Err("task no longer available".into());
            }
        }
        // Serialize subscription and snapshot with the publisher. Never hold a
        // runtime lock or keep an instance alive while writing to a client.
        let state = item.monitor.lock().unwrap();
        let events = item.events.subscribe();
        Ok((item.event(EventKind::Snapshot, &state), events))
    }

    pub(super) async fn stream_events(&self, id: String, mut stream: UnixStream) -> io::Result<()> {
        let (first, mut events) = match self.subscribe(&id).await {
            Ok(pair) => pair,
            Err(error) => return protocol::send(&mut stream, &Result::<Event>::Err(error)).await,
        };
        protocol::send(&mut stream, &Result::Ok(first)).await?;
        loop {
            let next = tokio::select! {
                _ = stream.read_u8() => return Ok(()),
                event = events.recv() => event.map_err(|_| "event stream interrupted, resubscribe for a fresh snapshot".to_owned()),
            };
            let finished = matches!(
                &next,
                Err(_)
                    | Ok(Event {
                        kind: EventKind::Removed,
                        ..
                    })
            );
            tokio::time::timeout(Duration::from_secs(5), protocol::send(&mut stream, &next))
                .await??;
            if finished {
                return Ok(());
            }
        }
    }
}
