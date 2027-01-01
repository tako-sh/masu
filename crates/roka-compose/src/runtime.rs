//! Project operations use only the local Roka API. Never resolve a container
//! name a second time during a mutation or replay a lost launch response.
use crate::{
    BuildMode, Condition, ImageAction, Plan, PlannedService, Result, Value,
    model::project_name,
    plan::{OWNER, PROJECT, SERVICE, pinned, scope},
    text,
};
use roka_builder::{BuildOptions, ImageRef, NetworkMode, Platform};
use roka_oci::{client, observe::Condition as Ready, service::Service};
mod readiness;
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
    /// (Published loopback port, service port).
    pub ports: Vec<(u16, u16)>,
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
        let ports = crate::array(&v["ports"])?
            .iter()
            .map(|v| {
                let port = |k: &str| {
                    v[k].as_u64()
                        .and_then(|n| u16::try_from(n).ok())
                        .ok_or("invalid port")
                };
                Ok((port("host")?, port("target")?))
            })
            .collect::<Result<_>>()?;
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

    async fn build_image(&self) -> Result<String> {
        let build = self.build.as_ref().ok_or("service has no build context")?;
        let tag = client::local_tag(&self.reference()?);
        let mut opts = BuildOptions::new(&build.context);
        opts.dockerfile = build.dockerfile.clone();
        opts.target = build.target.clone();
        opts.build_args = build.args.clone();
        opts.no_cache = build.no_cache;
        opts.pull = build.pull;
        opts.capture_output = true;
        if let Some(platform) = &self.platform {
            opts.platform = Platform::parse(platform).map_err(|e| e.to_string())?;
        }
        if build.network == "none" {
            opts.network = NetworkMode::None;
        }
        let image = roka_builder::build(opts).await.map_err(|e| e.to_string())?;
        if !client::reuse_image(&image.config_id, Some(&tag)).await? {
            let (layout, manifest) = image.runtime_layout().map_err(|e| e.to_string())?;
            let id = client::import_layout(layout.path(), &manifest, &image.config_id).await?;
            client::image_tag(&id, &tag).await?;
        }
        Ok(image.config_id)
    }

    async fn pull_image(&self) -> Result<String> {
        let reference = self.reference()?;
        let id = client::pull(&reference, self.platform.as_deref()).await?;
        client::image_tag(&id, &client::local_tag(&reference)).await?;
        Ok(id)
    }

    async fn prepare(&self, action: ImageAction) -> Result<String> {
        match action {
            ImageAction::Build => return self.build_image().await,
            ImageAction::Pull => return self.pull_image().await,
            ImageAction::Skip => return Err("cannot prepare a scaled-down service".into()),
            _ => {}
        }
        let reference = self.reference()?;
        let alias = if pinned(&reference) {
            reference
        } else {
            client::local_tag(&reference)
        };
        match client::inspect_image(&alias).await {
            Ok(info) => Ok(format!("sha256:{}", text(&info["Id"])?)),
            Err(e) if e == "image not found" => match action {
                ImageAction::LocalOrBuild => self.build_image().await,
                ImageAction::LocalOrPull => self.pull_image().await,
                _ if self.build.is_some() => Err("missing local image with --no-build".into()),
                _ if self.pull_policy == "never" => {
                    Err("missing local image with pull_policy: never".into())
                }
                _ => Err(e.into()),
            },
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

    /// Build and locally tag each buildable service.
    pub async fn build(&self) -> Result<()> {
        let _lock = self.lock().await?;
        for s in self.services.iter().filter(|s| s.build.is_some()) {
            s.build_image()
                .await
                .map_err(|e| format!("building {}: {e}", s.name))?;
        }
        Ok(())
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
        if !self.launch {
            return Err("cannot start containers with an operation plan".into());
        }
        self.validate_dependencies()?;
        let _lock = self.lock().await?;
        let mut desired = BTreeMap::new();
        for s in &self.services {
            if s.replicas > 128 {
                return Err("too many replicas".into());
            }
            if let Some(platform) = &s.platform
                && Platform::parse(platform).map_err(|e| e.to_string())?.arch
                    != Platform::host().arch
            {
                return Err(format!("{} requires non-native platform {platform}", s.name).into());
            }
            s.reference().map_err(|e| format!("{}: {e}", s.name))?;
            for index in 1..=s.replicas {
                let mut req = s.request.clone();
                req.name = Some(s.container_name(&self.name, index));
                req.labels.push((SLOT.into(), index.to_string()));
                roka_oci::spec::Spec::try_from(req.clone())
                    .map_err(|e| format!("{}: {e}", s.name))?;
                if desired.insert((s.name.clone(), index), req).is_some() {
                    return Err(format!("duplicate service '{}'", s.name).into());
                }
            }
        }
        for s in &self.services {
            let action = s.image_action(options.build);
            if action == ImageAction::Skip {
                continue;
            }
            let image = s
                .prepare(action)
                .await
                .map_err(|e| format!("preparing {}: {e}", s.name))?;
            for index in 1..=s.replicas {
                let req = desired.get_mut(&(s.name.clone(), index)).unwrap();
                req.image.clone_from(&image);
                let hash = hex::encode(Sha256::digest(
                    serde_json::to_vec(req).map_err(|e| e.to_string())?,
                ));
                req.labels.push((HASH.into(), hash));
            }
        }
        let deadline = Instant::now()
            .checked_add(options.timeout)
            .ok_or("invalid wait timeout")?;
        let mut previous = BTreeMap::new();
        for old in containers(&self.name).await? {
            let key = (old.service.clone(), old.number);
            if !desired.contains_key(&key) {
                if (options.remove_orphans && !self.declared.contains(&old.service))
                    || self.services.iter().any(|s| s.name == old.service)
                {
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
                let id = reconcile(req, previous.remove(&key), options.force_recreate)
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

async fn reconcile(request: Service, previous: Option<Container>, force: bool) -> Result<String> {
    if let Some(old) = previous {
        if !force
            && request
                .labels
                .iter()
                .any(|(k, v)| k == HASH && v == &old.hash)
        {
            if !matches!(old.state.as_str(), "running" | "restarting") {
                client::start(&old.id).await?;
            }
            return Ok(old.id);
        }
        old.remove(None).await?;
    }
    client::run(request).await.map_err(Into::into)
}
