//! Project operations use only the local Roka API. Never resolve a container
//! name a second time during a mutation or replay a lost launch response.
use crate::{
    BuildMode, Condition, ImageAction, Plan, PlannedService, Result, UpdateOrder, Value,
    model::project_name,
    plan::{OWNER, PROJECT, SERVICE, pinned, scope},
    text,
};
use roka_builder::ImageRef;
mod build;
use roka_oci::{client, observe::Condition as Ready, service::Service};
mod preview;
mod readiness;
pub use preview::{Change, ChangeAction};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    time::Duration,
};
use tokio::time::Instant;

const SLOT: &str = "com.docker.compose.container-number";
const HASH: &str = "com.docker.compose.config-hash";

/// Options for [`Plan::down`]. By default, keep volumes and unrelated tasks.
#[derive(Clone, Copy, Debug, Default)]
pub struct DownOptions {
    pub remove_volumes: bool,
    pub remove_orphans: bool,
    /// Override the service stop grace period.
    pub timeout: Option<Duration>,
}

#[derive(Clone, Copy, Debug)]
pub struct UpOptions {
    pub build: BuildMode,
    pub force_recreate: bool,
    pub remove_orphans: bool,
    pub wait: bool,
    pub timeout: Duration,
}

impl Default for UpOptions {
    fn default() -> Self {
        Self {
            build: BuildMode::Missing,
            force_recreate: false,
            remove_orphans: false,
            wait: false,
            timeout: Duration::from_secs(120),
        }
    }
}

/// Project inventory without application arguments, environments or label values.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct Container {
    #[serde(rename = "ID")]
    pub id: String,
    pub name: String,
    pub service: String,
    pub number: u32,
    pub image: String,
    pub state: String,
    pub health: String,
    pub exit_code: i32,
    /// Published TCP (loopback port, service port).
    pub ports: Vec<(u16, u16)>,
    /// Published UDP (loopback port, service port).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub udp_ports: Vec<(u16, u16)>,
    #[serde(skip)]
    hash: String,
    #[serde(skip)]
    grace: u64,
    #[serde(skip)]
    started_at: Option<i64>,
    #[serde(skip)]
    restart_count: Option<u64>,
}

impl Container {
    fn parse(v: &Value, project: &str) -> Result<Self> {
        let labels = &v["labels"];
        if labels[OWNER] != "true" || labels[PROJECT] != project {
            return Err("unexpected Compose project in runtime response".into());
        }
        let mut ports = vec![];
        let mut udp_ports = vec![];
        for v in crate::array(&v["ports"])? {
            let port = |k: &str| {
                v[k].as_u64()
                    .and_then(|n| u16::try_from(n).ok())
                    .ok_or("invalid port")
            };
            let pair = (port("host")?, port("target")?);
            match v.get("protocol").map(text).transpose()? {
                None | Some("tcp") => ports.push(pair),
                Some("udp") => udp_ports.push(pair),
                _ => return Err("invalid published port protocol".into()),
            }
        }
        Ok(Self {
            id: text(&v["id"])?.into(),
            name: text(&v["name"])?.into(),
            service: text(&labels[SERVICE])?.into(),
            number: text(&labels[SLOT])?
                .parse()
                .map_err(|_| "invalid container number")?,
            image: text(&labels["sh.roka.image"])?.into(),
            state: text(&v["state"])?.into(),
            health: v["health"].as_str().unwrap_or_default().into(),
            exit_code: v["exit_code"]
                .as_i64()
                .and_then(|code| i32::try_from(code).ok())
                .unwrap_or(if v["state"] == "exited" { -1 } else { 0 }),
            started_at: v["started_at"].as_i64(),
            restart_count: v["restart_count"].as_u64(),
            ports,
            udp_ports,
            hash: text(&labels[HASH])?.into(),
            grace: v["stop_timeout"].as_u64().unwrap_or(10),
        })
    }

    async fn stop(&self, timeout: Option<Duration>) -> Result<()> {
        if matches!(self.state.as_str(), "running" | "restarting") {
            let grace = timeout.map_or(self.grace, |d| {
                d.as_secs().saturating_add(u64::from(d.subsec_nanos() != 0))
            });
            client::stop(&self.id, grace).await?;
        }
        Ok(())
    }

    async fn remove(&self, timeout: Option<Duration>) -> Result<()> {
        self.stop(timeout).await?;
        client::remove_stopped(&self.id).await.map_err(Into::into)
    }
}

/// Query by stable project identity even if the original file was removed.
pub async fn containers(project: &str) -> Result<Vec<Container>> {
    project_name(project)?;
    let mut list = client::list(&[format!("{OWNER}=true"), format!("{PROJECT}={project}")])
        .await?
        .iter()
        .map(|v| Container::parse(v, project))
        .collect::<Result<Vec<_>>>()?;
    list.sort_by(|a, b| (&a.service, a.number).cmp(&(&b.service, b.number)));
    Ok(list)
}

impl PlannedService {
    fn reference(&self) -> Result<String> {
        let image = &self.request.image;
        if pinned(image) && self.build.is_none() {
            return Ok(format!("sha256:{}", image.trim_start_matches("sha256:")));
        }
        let reference = ImageRef::parse(image).map_err(|_| "invalid image reference")?;
        if reference.digest.is_some() && self.build.is_some() {
            return Err("cannot build an image with a digest tag".into());
        }
        Ok(reference.canonical_name())
    }

    async fn pull_image(&self) -> Result<String> {
        let reference = self.reference()?;
        let id = client::pull(&reference, self.platform.as_deref()).await?;
        client::image_tag(&id, &client::local_tag(&reference)).await?;
        Ok(id)
    }

    async fn prepare(&self, plan: &Plan, action: ImageAction) -> Result<String> {
        if let Some(id) = self.local_image(action).await? {
            return Ok(id);
        }
        match action {
            ImageAction::Build | ImageAction::LocalOrBuild => plan.build_local(self).await,
            ImageAction::Pull | ImageAction::LocalOrPull => self.pull_image().await,
            _ => Err("cannot prepare a scaled-down service".into()),
        }
    }

    // None means a build or pull is necessary. Preview stops at this boundary.
    async fn local_image(&self, action: ImageAction) -> Result<Option<String>> {
        if matches!(
            action,
            ImageAction::Build | ImageAction::Pull | ImageAction::Skip
        ) {
            return Ok(None);
        }
        let reference = self.reference()?;
        let alias = if pinned(&reference) {
            reference
        } else {
            client::local_tag(&reference)
        };
        let local = client::inspect_image(&alias).await;
        let platform = self
            .platform
            .as_deref()
            .map(|p| roka_oci::images::runtime_architecture(Some(p)))
            .transpose()?;
        let fallback = action != ImageAction::LocalOnly;
        match local {
            Ok(info) if platform.is_some_and(|arch| info["Architecture"] != arch) => {
                if fallback {
                    Ok(None)
                } else {
                    Err("local image does not match requested platform".into())
                }
            }
            Ok(info) => Ok(Some(format!("sha256:{}", text(&info["Id"])?))),
            Err(e) if e == "image not found" && fallback => Ok(None),
            Err(e) if e == "image not found" && self.build.is_some() => {
                Err("missing local image with --no-build".into())
            }
            Err(e) if e == "image not found" && self.pull_policy == "never" => {
                Err("missing local image with pull_policy: never".into())
            }
            Err(e) => Err(e.into()),
        }
    }
}

impl Plan {
    async fn lock(&self) -> Result<File> {
        project_name(&self.name)?;
        client::check_runtime().await?;
        let path = roka_oci::run_dir().join(format!("{}.lock", scope(&self.name)));
        let file = File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(|e| e.to_string())?;
        file.try_lock()
            .map_err(|_| format!("another Compose operation holds project '{}'", self.name))?;
        Ok(file)
    }

    pub async fn pull(&self) -> Result<()> {
        let _lock = self.lock().await?;
        for s in self
            .services
            .iter()
            .filter(|s| s.build.is_none() && !pinned(&s.request.image) && s.pull_policy != "never")
        {
            s.pull_image()
                .await
                .map_err(|e| format!("pulling {}: {e}", s.name))?;
        }
        Ok(())
    }

    pub async fn ps(&self) -> Result<Vec<Container>> {
        let mut list = containers(&self.name).await?;
        list.retain(|item| self.services.iter().any(|s| s.name == item.service));
        Ok(list)
    }

    /// Resolve mutable references once, without changing any running containers.
    /// Persist these local config IDs together with the corresponding image artifacts.
    pub async fn prepare_images(&self, mode: BuildMode) -> Result<BTreeMap<String, String>> {
        let _lock = self.lock().await?;
        self.resolve_images(mode).await
    }

    async fn resolve_images(&self, mode: BuildMode) -> Result<BTreeMap<String, String>> {
        let mut images = BTreeMap::new();
        for s in &self.services {
            let action = s.image_action(mode);
            if action == ImageAction::Skip {
                continue;
            }
            let image = s
                .prepare(self, action)
                .await
                .map_err(|e| format!("preparing {}: {e}", s.name))?;
            if !pinned(&image) {
                return Err("supervisor returned an invalid image ID".into());
            }
            images.insert(s.name.clone(), image);
        }
        Ok(images)
    }

    /// Produce one validated launch request for an external controller. The
    /// caller may assign a unique generation name and stage a replacement
    /// alongside the old task. Routing and retirement remain caller decisions.
    pub fn replica_request(&self, service: &str, number: u32, image_id: &str) -> Result<Service> {
        if !self.launch {
            return Err("operation plan has no launch inputs".into());
        }
        let s = self.service(service).ok_or("service is not selected")?;
        if number == 0 || number > s.replicas || !pinned(image_id) {
            return Err("expected a configured replica and a local SHA-256 image ID".into());
        }
        let mut request = s.replica(&self.name, number);
        pin_request(&mut request, image_id)?;
        roka_oci::spec::Spec::try_from(request.clone())?;
        Ok(request)
    }

    fn should_remove(&self, old: &Container, options: UpOptions) -> bool {
        (options.remove_orphans && !self.declared.contains(&old.service))
            || self.services.iter().any(|s| s.name == old.service)
    }

    fn desired(&self) -> Result<BTreeMap<(String, u32), Service>> {
        if !self.launch {
            return Err("cannot start containers with an operation plan".into());
        }
        self.validate_dependencies()?;
        let mut desired = BTreeMap::new();
        for s in &self.services {
            if s.replicas > 128 {
                return Err("too many replicas".into());
            }
            if s.replicas > 0 {
                roka_oci::images::runtime_architecture(s.platform.as_deref())
                    .map_err(|e| format!("{}: {e}", s.name))?;
            }
            s.reference().map_err(|e| format!("{}: {e}", s.name))?;
            for index in 1..=s.replicas {
                let req = s.replica(&self.name, index);
                roka_oci::spec::Spec::try_from(req.clone())
                    .map_err(|e| format!("{}: {e}", s.name))?;
                if desired.insert((s.name.clone(), index), req).is_some() {
                    return Err(format!("duplicate service '{}'", s.name).into());
                }
            }
        }
        Ok(desired)
    }

    /// Reconcile by service and replica, pinning and validating all images
    /// before replacing any container. A matching running task is left intact.
    pub async fn up(&self, options: UpOptions) -> Result<Vec<Container>> {
        self.up_with_warnings(options, |_| {}).await
    }

    /// Like up, reporting skipped optional prerequisites to the caller.
    pub async fn up_with_warnings(
        &self,
        options: UpOptions,
        mut warn: impl FnMut(String),
    ) -> Result<Vec<Container>> {
        let mut desired = self.desired()?;
        let _lock = self.lock().await?;
        let images = self.resolve_images(options.build).await?;
        for ((name, _), req) in &mut desired {
            pin_request(req, &images[name])?;
        }
        let deadline = Instant::now()
            .checked_add(options.timeout)
            .ok_or("invalid wait timeout")?;
        let mut previous = BTreeMap::new();
        for old in containers(&self.name).await? {
            let key = (old.service.clone(), old.number);
            if !desired.contains_key(&key) {
                if self.should_remove(&old, options) {
                    old.remove(None).await?;
                }
            } else if previous.insert(key, old).is_some() {
                return Err("duplicate Compose replica".into());
            }
        }
        let mut started: BTreeMap<&str, Vec<String>> = BTreeMap::new();
        for service in &self.services {
            if service.replicas == 0 {
                started.insert(&service.name, vec![]);
                continue;
            }
            let mut dependencies = BTreeMap::new();
            let graph = self.dependency_graph();
            for (dep, edge) in graph.dependencies(&service.name).unwrap() {
                let Some(ids) = started.get(dep.as_str()) else {
                    // A declared but unselected service belongs to another host.
                    if graph.dependencies(dep).is_none() {
                        warn(format!(
                            "{}: optional dependency {dep} is absent",
                            service.name
                        ));
                    }
                    continue;
                };
                let expected = match edge.condition {
                    Condition::Started => Ready::Started,
                    Condition::Healthy => Ready::Healthy,
                    Condition::Completed => Ready::Completed,
                };
                if edge.required {
                    dependencies.insert(dep.as_str(), (ids.as_slice(), expected));
                } else if let Some(reason) = readiness::optional_failure(ids, expected, deadline)
                    .await
                    .map_err(|e| format!("{dep}: {e}"))?
                {
                    warn(format!(
                        "{}: optional dependency {dep}: {reason}",
                        service.name
                    ));
                }
            }
            if !dependencies.is_empty() {
                self.wait_group(&dependencies, deadline).await?;
            }
            let mut ids = vec![];
            for index in 1..=service.replicas {
                let key = (service.name.clone(), index);
                let req = desired.remove(&key).unwrap();
                let id = reconcile(
                    service,
                    req,
                    previous.remove(&key),
                    options.force_recreate,
                    deadline,
                )
                .await
                .map_err(|e| format!("starting {}: {e}", service.name))?;
                ids.push(id);
            }
            started.insert(&service.name, ids);
        }
        if options.wait {
            let mut targets = BTreeMap::new();
            for s in &self.services {
                if let Some(ids) = started.get(s.name.as_str()).filter(|ids| !ids.is_empty()) {
                    let expected = if s.completion_required {
                        Ready::Completed
                    } else {
                        Ready::Ready
                    };
                    targets.insert(s.name.as_str(), (ids.as_slice(), expected));
                }
            }
            return self.wait_group(&targets, deadline).await;
        }
        self.ps().await
    }

    /// Stop in reverse dependency order. Task records and volumes survive.
    pub async fn stop(&self, timeout: Option<Duration>) -> Result<()> {
        let _lock = self.lock().await?;
        let list = self.ps().await?;
        for s in self.services.iter().rev() {
            for item in list.iter().filter(|c| c.service == s.name) {
                item.stop(timeout).await?;
            }
        }
        Ok(())
    }

    /// Start stopped containers in dependency order, leaving running tasks alone.
    pub async fn start(&self) -> Result<()> {
        self.start_existing(false, None).await
    }

    /// Stop and start each existing container in dependency order.
    pub async fn restart(&self, timeout: Option<Duration>) -> Result<()> {
        self.start_existing(true, timeout).await
    }

    async fn start_existing(&self, restart: bool, timeout: Option<Duration>) -> Result<()> {
        let _lock = self.lock().await?;
        let list = self.ps().await?;
        for s in &self.services {
            for item in list.iter().filter(|c| c.service == s.name) {
                if restart {
                    item.stop(timeout).await?;
                }
                if restart || item.state != "running" {
                    client::start(&item.id).await?;
                }
            }
        }
        Ok(())
    }

    /// Delete owned containers. Removing declared project volumes requires
    /// a full project plan, even with orphan removal.
    pub async fn down(&self, options: DownOptions) -> Result<()> {
        // The volume declarations are project-wide. A volume belonging to an
        // unselected service can be idle and therefore removable on this host.
        if options.remove_volumes && !self.volumes.is_empty() {
            let selected: BTreeSet<_> = self.services.iter().map(|s| s.name.as_str()).collect();
            if self
                .dependency_graph()
                .order()
                .iter()
                .any(|s| !selected.contains(s.as_str()))
            {
                return Err("removing project volumes requires a full Compose plan".into());
            }
        }
        let _lock = self.lock().await?;
        let mut list = containers(&self.name).await?;
        list.sort_by_key(|c| self.services.iter().position(|s| s.name == c.service));
        for item in list.iter().rev() {
            if (options.remove_orphans && !self.declared.contains(&item.service))
                || self.services.iter().any(|s| s.name == item.service)
            {
                item.remove(options.timeout).await?;
            }
        }
        if options.remove_volumes {
            let existing: BTreeSet<_> = client::volumes().await?.into_iter().collect();
            let prefix = format!("{}_", scope(&self.name));
            for volume in &self.volumes {
                if volume.starts_with(&prefix) && existing.contains(volume) {
                    client::remove_volume(volume).await?;
                }
            }
        }
        Ok(())
    }
}

impl PlannedService {
    fn replica(&self, project: &str, number: u32) -> Service {
        let mut req = self.request.clone();
        req.name = Some(self.container_name(project, number));
        req.labels.push((SLOT.into(), number.to_string()));
        req
    }
}

fn pin_request(request: &mut Service, image_id: &str) -> Result<()> {
    request.image = format!("sha256:{}", image_id.trim_start_matches("sha256:"));
    let hash = hex::encode(Sha256::digest(
        serde_json::to_vec(request).map_err(|e| e.to_string())?,
    ));
    request.labels.push((HASH.into(), hash));
    Ok(())
}

async fn reconcile(
    service: &PlannedService,
    request: Service,
    previous: Option<Container>,
    force: bool,
    deadline: Instant,
) -> Result<String> {
    let Some(old) = previous else {
        return Ok(client::run(request).await?);
    };
    let running = matches!(old.state.as_str(), "running" | "restarting");
    match preview::existing(service, &request, &old, force).0 {
        ChangeAction::Keep => return Ok(old.id),
        ChangeAction::Start => {
            client::start(&old.id).await?;
            return Ok(old.id);
        }
        _ => {}
    }
    let Some(update) = service.update_config else {
        old.remove(None).await?;
        return Ok(client::run(request).await?);
    };
    // Keep the predecessor by ID until its replacement passes the monitor.
    // A second name avoids freeing the original slot before a possible rollback.
    let mut next = request;
    if next.name.as_ref() == Some(&old.name) {
        next.name = Some(format!("roka-next-{}", old.id));
    }
    let stopped = running && update.order == UpdateOrder::StopFirst;
    if stopped {
        old.stop(None).await?;
    }
    let id = match client::run_checked(next).await {
        Ok(id) => id,
        Err(e) => {
            // A lost response might still have launched a task. Never overlap
            // writers or replay a launch with an unknown outcome.
            if stopped && !matches!(e, client::InstanceError::OutcomeUnknown(_)) {
                client::start(&old.id).await?;
            }
            return Err(e.into());
        }
    };
    let (condition, stable) = if service.completion_required {
        (Ready::Completed, Duration::ZERO)
    } else {
        (Ready::Ready, update.monitor)
    };
    if let Err(error) = client::wait_ready(
        &id,
        condition,
        stable,
        deadline.saturating_duration_since(Instant::now()),
    )
    .await
    {
        // Only restore a stopped writer after the candidate has been removed.
        client::remove(&id)
            .await
            .map_err(|cleanup| format!("{error}. Could not remove replacement: {cleanup}"))?;
        if stopped {
            client::start(&old.id)
                .await
                .map_err(|restore| format!("{error}. Could not restore predecessor: {restore}"))?;
        }
        return Err(error.into());
    }
    if stopped {
        client::remove_stopped(&old.id).await?;
    } else {
        old.remove(None).await?;
    }
    Ok(id)
}
