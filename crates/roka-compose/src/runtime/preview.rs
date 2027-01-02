use super::*;

/// A read-only per-replica decision. No labels, environment or secret values.
#[derive(Debug, Clone, Serialize)]
pub struct Change {
    pub service: String,
    pub number: u32,
    pub action: ChangeAction,
    pub reason: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ChangeAction {
    Create,
    Keep,
    Start,
    Recreate,
    Remove,
    /// The final decision needs a build or registry lookup.
    Pending,
}

impl ChangeAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Keep => "keep",
            Self::Start => "start",
            Self::Recreate => "recreate",
            Self::Remove => "remove",
            Self::Pending => "pending",
        }
    }
}

pub(super) fn existing(
    service: &PlannedService,
    request: &Service,
    old: &Container,
    force: bool,
) -> (ChangeAction, &'static str) {
    use ChangeAction::*;
    if force {
        return (Recreate, "forced");
    }
    if !request
        .labels
        .iter()
        .any(|(k, v)| k == HASH && v == &old.hash)
    {
        return (Recreate, "configuration or image changed");
    }
    if matches!(old.state.as_str(), "running" | "restarting") {
        (Keep, "unchanged")
    } else if !service.completion_required {
        (Start, "stopped")
    } else if old.state == "exited" && old.exit_code == 0 {
        (Keep, "completed")
    } else {
        (Recreate, "job incomplete")
    }
}

impl Plan {
    /// Compare against this supervisor without pulling, building or modifying tasks.
    /// A snapshot only. Up rechecks the actual image and inventory before applying.
    pub async fn preview(&self, options: UpOptions) -> Result<Vec<Change>> {
        let mut desired = self.desired()?;
        let mut previous = BTreeMap::new();
        for old in containers(&self.name).await? {
            if previous
                .insert((old.service.clone(), old.number), old)
                .is_some()
            {
                return Err("duplicate Compose replica".into());
            }
        }
        let mut changes = vec![];
        for service in self.services.iter().filter(|s| s.replicas > 0) {
            let action = service.image_action(options.build);
            let image = service
                .local_image(action)
                .await
                .map_err(|e| format!("preparing {}: {e}", service.name))?
                .ok_or(match action {
                    ImageAction::Build | ImageAction::LocalOrBuild => "build required",
                    _ => "pull required",
                });
            for number in 1..=service.replicas {
                let key = (service.name.clone(), number);
                let old = previous.remove(&key);
                let (action, reason) = match (old, &image) {
                    (None, _) => (
                        ChangeAction::Create,
                        image.as_ref().err().copied().unwrap_or("missing replica"),
                    ),
                    (Some(_), Err(reason)) if !options.force_recreate => {
                        (ChangeAction::Pending, *reason)
                    }
                    (Some(old), _) => {
                        let request = desired.get_mut(&key).unwrap();
                        if let Ok(id) = &image {
                            pin_request(request, id)?;
                        }
                        existing(service, request, &old, options.force_recreate)
                    }
                };
                changes.push(Change {
                    service: key.0,
                    number,
                    action,
                    reason,
                });
            }
        }
        for ((service, number), old) in previous {
            if self.should_remove(&old, options) {
                let reason = if self.declared.contains(&service) {
                    "scaled down"
                } else {
                    "orphan"
                };
                changes.push(Change {
                    service,
                    number,
                    action: ChangeAction::Remove,
                    reason,
                });
            }
        }
        Ok(changes)
    }
}
