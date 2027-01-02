//! Compile a resolved document into project-scoped service requests.
//! Extensions never participate in runtime fingerprints or ownership labels.
use crate::{
    Build, Condition, Dependency, DependencyGraph, Project, Result, Selection, Value, identifier,
    keys, map, model::project_name, service, text,
};
use roka_oci::service::Service;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

pub(crate) const PROJECT: &str = "com.docker.compose.project";
pub(crate) const SERVICE: &str = "com.docker.compose.service";
pub(crate) const OWNER: &str = "sh.roka.compose";

/// Replacement constraints. A controller can apply these to its own rollout.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateConfig {
    pub order: UpdateOrder,
    pub monitor: Duration,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UpdateOrder {
    StopFirst,
    StartFirst,
}

impl UpdateConfig {
    fn parse(value: &Value) -> Result<Self> {
        keys(value, &["order", "monitor"])?;
        let order = match value
            .get("order")
            .map(text)
            .transpose()?
            .unwrap_or("stop-first")
        {
            "start-first" => UpdateOrder::StartFirst,
            "stop-first" => UpdateOrder::StopFirst,
            _ => return Err("invalid deploy.update_config.order".into()),
        };
        let monitor = match value.get("monitor") {
            Some(v) => roka_oci::service::parse_duration(&crate::scalar(v)?)
                .ok_or("invalid deploy.update_config.monitor")?,
            None => Duration::from_secs(5),
        };
        Ok(Self { order, monitor })
    }
}

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuildMode {
    #[default]
    Missing,
    Always,
    Never,
}

/// Image preparation for one service during up, before platform-specific I/O.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageAction {
    Skip,
    Build,
    Pull,
    LocalOnly,
    LocalOrBuild,
    LocalOrPull,
}

#[derive(Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PlannedService {
    pub name: String,
    /// Template with an image reference. The engine pins a concrete image and
    /// assigns each replica its own name immediately before launch.
    pub request: Service,
    pub replicas: u32,
    /// Another service requires this one to exit successfully.
    pub completion_required: bool,
    #[serde(default)]
    pub update_config: Option<UpdateConfig>,
    pub build: Option<Build>,
    /// Only explicit image names are eligible for registry publication.
    #[serde(default)]
    pub explicit_image: bool,
    pub pull_policy: String,
    pub platform: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Plan {
    pub name: String,
    /// Dependency order, with deterministic tie breaking.
    pub services: Vec<PlannedService>,
    pub volumes: Vec<String>,
    #[serde(default)]
    pub build_inputs: BTreeMap<String, Build>,
    graph: DependencyGraph,
    pub(crate) launch: bool,
    // Disabled profiles and unselected services are never orphans.
    pub(crate) declared: BTreeSet<String>,
}

pub(crate) fn scope(project: &str) -> String {
    // The runtime reserves the first underscore as the volume separator.
    // Keep Compose separate from CLI volumes even for a project named "local".
    format!(
        "compose-{}",
        hex::encode(&Sha256::digest(project.as_bytes())[..16])
    )
}

impl Plan {
    pub(crate) fn new<S: AsRef<str>>(
        project: &Project,
        selection: Option<(&[S], Selection)>,
        launch: bool,
    ) -> Result<Self> {
        if selection.is_some_and(|(names, _)| names.is_empty()) {
            return Err("no services selected".into());
        }
        let name = project.name()?;
        project_name(name)?;
        let model = &project.model;
        keys(
            model,
            &[
                "version", "name", "services", "networks", "volumes", "secrets", "configs",
            ],
        )?;
        let mut volumes = vec![];
        for kind in ["volumes", "networks"] {
            if let Some(resources) = model.get(kind) {
                for (key, spec) in map(resources)? {
                    identifier(key)?;
                    keys(
                        spec,
                        if kind == "volumes" {
                            &["driver"]
                        } else {
                            &["driver", "internal", "enable_ipv6"]
                        },
                    )
                    .map_err(|e| format!("{kind}.{key}: {e}"))?;
                    if let Some(driver) = spec.get("driver")
                        && driver != if kind == "volumes" { "local" } else { "bridge" }
                    {
                        return Err(format!("unsupported {kind}.{key} driver").into());
                    }
                    if kind == "volumes" {
                        volumes.push(format!("{}_{key}", scope(name)));
                    }
                }
            }
        }
        let definitions = map(&model["services"])?;
        if definitions.is_empty() {
            return Err("no active services".into());
        }
        let graph = project.dependency_graph()?;
        let selected = match selection {
            Some((names, mode)) => graph.select(names, mode)?,
            None => graph.order().iter().map(String::as_str).collect(),
        };
        // An incoming completion edge makes this a job even if its consumer
        // runs elsewhere. Derive this from the full graph before projecting.
        let jobs: BTreeSet<_> = graph
            .order()
            .iter()
            .flat_map(|name| graph.dependencies(name).unwrap())
            .filter(|(_, dep)| dep.condition == Condition::Completed)
            .map(|(target, _)| target.as_str())
            .collect();
        let mut services = Vec::with_capacity(selected.len());
        let mut names = BTreeSet::new();
        let mut published = BTreeSet::new();
        for key in selected {
            let mut entry = PlannedService::new(project, key, &definitions[key], launch)
                .map_err(|e| format!("services.{key}: {e}"))?;
            entry.completion_required = jobs.contains(key);
            // Only native Linux offers a user manager for durable job records.
            // In the Mac VM observe the exit of an ordinary non-restarting task.
            entry.request.job = entry.completion_required && cfg!(target_os = "linux");
            if entry.completion_required && entry.request.restart.is_some() {
                return Err(format!("job {key} cannot restart").into());
            }
            for index in 1..=entry.replicas {
                if !names.insert(entry.container_name(name, index)) {
                    return Err(format!("duplicate container name for {key}").into());
                }
                for (protocol, ports) in [
                    ("tcp", &entry.request.ports),
                    ("udp", &entry.request.udp_ports),
                ] {
                    for host in ports.iter().filter_map(|p| p.host) {
                        if !published.insert((protocol, host)) {
                            return Err(
                                format!("duplicate published port {host}/{protocol}").into()
                            );
                        }
                    }
                }
            }
            services.push(entry);
        }
        let mut plan = Self {
            name: name.into(),
            services,
            volumes,
            build_inputs: BTreeMap::new(),
            graph,
            launch,
            declared: definitions
                .keys()
                .chain(&project.inactive_services)
                .cloned()
                .collect(),
        };
        plan.collect_build_inputs(project)?;
        plan.validate_dependencies()?;
        Ok(plan)
    }

    // Check again before launch because a plan can cross the VM boundary.
    // Only local edges participate in ordering and replica checks.
    pub(crate) fn validate_dependencies(&self) -> Result<()> {
        let replicas: BTreeMap<_, _> = self
            .services
            .iter()
            .map(|s| (&s.name, s.replicas))
            .collect();
        if !self
            .graph
            .order()
            .iter()
            .filter(|name| replicas.contains_key(name))
            .eq(self.services.iter().map(|s| &s.name))
        {
            return Err("service selection does not match dependency order".into());
        }
        for service in &self.services {
            for (dep, settings) in self.graph.dependencies(&service.name).unwrap() {
                if settings.restart {
                    return Err(format!(
                        "services.{}: depends_on.restart is unsupported",
                        service.name
                    )
                    .into());
                }
                if settings.required && service.replicas > 0 && replicas.get(dep) == Some(&0) {
                    return Err(format!("dependency {dep} has no replicas").into());
                }
            }
        }
        Ok(())
    }

    /// Resolve a declared Compose volume key to the supervisor's qualified name.
    pub fn volume_name(&self, key: &str) -> Option<&str> {
        let name = format!("{}_{key}", scope(&self.name));
        self.volumes
            .iter()
            .find(|n| **n == name)
            .map(String::as_str)
    }

    /// Look up a selected service by Compose name.
    pub fn service(&self, name: &str) -> Option<&PlannedService> {
        self.services.iter().find(|s| s.name == name)
    }

    /// Customize a selected service, for example to attach a network before launch.
    pub fn service_mut(&mut self, name: &str) -> Option<&mut PlannedService> {
        self.services.iter_mut().find(|s| s.name == name)
    }

    /// Add a DNS name to one project network. Multi-network services must
    /// specify the Compose network key so an alias never leaks to another bridge.
    pub fn add_network_alias(
        &mut self,
        service: &str,
        network: Option<&str>,
        alias: &str,
    ) -> Result<()> {
        identifier(alias).map_err(|_| "invalid network alias")?;
        let network = network.map(|key| (key, format!("{}_{key}", scope(&self.name))));
        let request = &mut self
            .service_mut(service)
            .ok_or_else(|| format!("service '{service}' is not selected"))?
            .request;
        let mut candidates = request
            .networks
            .iter_mut()
            .filter(|n| n.dns && n.native_id.is_none());
        let attachment = if let Some((key, name)) = network {
            candidates
                .find(|n| n.name == name)
                .ok_or_else(|| format!("service '{service}' is not attached to network '{key}'"))?
        } else {
            let first = candidates.next().ok_or("service has no DNS network")?;
            if candidates.next().is_some() {
                return Err(format!(
                    "service '{service}' has multiple networks, specify a network"
                )
                .into());
            }
            first
        };
        if !attachment.aliases.iter().any(|n| n == alias) {
            attachment.aliases.push(alias.into());
        }
        Ok(())
    }

    /// The complete active project graph, independent of the local selection.
    pub fn dependency_graph(&self) -> &DependencyGraph {
        &self.graph
    }

    /// Direct (consumer, prerequisite, settings) edges leaving this selection.
    /// Satisfy these conditions before calling up. Only local edges are awaited.
    pub fn external_dependencies(&self) -> impl Iterator<Item = (&str, &str, &Dependency)> {
        self.graph
            .external_dependencies(self.services.iter().map(|s| s.name.as_str()))
    }

    /// Narrow the executable services without changing the project graph.
    /// Empty selections are rejected. Use Project::plan_for to compile
    /// independent assignments without reading unselected secrets and configs.
    pub fn select(&mut self, names: &[impl AsRef<str>], selection: Selection) -> Result<()> {
        if names.is_empty() {
            return Err("no services selected".into());
        }
        let selected: BTreeSet<_> = self.graph.select(names, selection)?.into_iter().collect();
        let current: BTreeSet<_> = self.services.iter().map(|s| s.name.as_str()).collect();
        if let Some(name) = selected.difference(&current).next() {
            return Err(format!("service '{name}' is outside this plan").into());
        }
        let builds = self
            .build_order(
                self.services
                    .iter()
                    .filter(|s| s.build.is_some() && selected.contains(s.name.as_str()))
                    .map(|s| s.name.as_str()),
            )?
            .into_iter()
            .filter(|name| !selected.contains(name))
            .map(|name| (name.to_owned(), self.build_spec(name).unwrap().clone()))
            .collect();
        self.build_inputs = builds;
        self.services.retain(|s| selected.contains(s.name.as_str()));
        Ok(())
    }
}

pub(crate) fn pinned(image: &str) -> bool {
    let digest = image.strip_prefix("sha256:").unwrap_or(image);
    digest.len() == 64 && digest.bytes().all(|b| matches!(b,b'0'..=b'9'|b'a'..=b'f'))
}

impl PlannedService {
    /// Select an immutable local image. No build context or registry lookup is
    /// needed on the destination once the controller imports that image.
    pub fn pin_image(&mut self, id: &str) -> Result<()> {
        if !pinned(id) {
            return Err("expected a local SHA-256 image ID".into());
        }
        self.request.image = format!("sha256:{}", id.trim_start_matches("sha256:"));
        self.pull_policy = "never".into();
        self.build = None;
        Ok(())
    }

    /// Explicit --build wins over the service policy. --no-build still permits
    /// an explicit registry pull. A local image ID never needs a registry.
    pub fn image_action(&self, mode: BuildMode) -> ImageAction {
        let build = self.build.is_some();
        if self.replicas == 0 {
            ImageAction::Skip
        } else if build
            && mode != BuildMode::Never
            && (mode == BuildMode::Always || self.pull_policy == "build")
        {
            ImageAction::Build
        } else if !build && pinned(&self.request.image) {
            ImageAction::LocalOnly
        } else if self.pull_policy == "always" {
            ImageAction::Pull
        } else if build && mode != BuildMode::Never {
            ImageAction::LocalOrBuild
        } else if build || self.pull_policy == "never" {
            ImageAction::LocalOnly
        } else {
            ImageAction::LocalOrPull
        }
    }

    pub(crate) fn container_name(&self, project: &str, index: u32) -> String {
        self.request
            .name
            .clone()
            .unwrap_or_else(|| format!("{project}-{}-{index}", self.name))
    }

    fn new(project: &Project, name: &str, s: &Value, launch: bool) -> Result<Self> {
        let mut resolved;
        let s = if s.get("env_file").is_some() {
            resolved = s.clone();
            if launch {
                let env = project
                    .deferred_env
                    .as_ref()
                    .ok_or("use resolve_deferred for env_file references")?;
                crate::model::service_env(&mut resolved, &project.directory, env)?;
            } else {
                resolved.as_object_mut().unwrap().remove("env_file");
            }
            &resolved
        } else {
            s
        };
        let platform = s.get("platform").map(text).transpose()?;
        let build = s
            .get("build")
            .map(|spec| Build::parse(project, spec, platform))
            .transpose()?;
        let update_config = s
            .pointer("/deploy/update_config")
            .map(UpdateConfig::parse)
            .transpose()?;
        let image = match s.get("image") {
            Some(value) => text(value)?.to_owned(),
            None if build.is_some() => format!("{}-{}", project.name()?, name.to_lowercase()),
            None => return Err("expected image or build".into()),
        };
        if image.is_empty() {
            return Err("empty image".into());
        }
        let request = service::create(project, name, s, &image, launch)?;
        if let Some(update) = update_config {
            if request.name.is_some() {
                return Err("update_config requires generated container names".into());
            }
            if update.order == UpdateOrder::StartFirst
                && request
                    .ports
                    .iter()
                    .chain(&request.udp_ports)
                    .any(|p| p.host.is_some())
            {
                return Err("start-first requires dynamic host ports".into());
            }
        }
        let replicas = s
            .get("scale")
            .or_else(|| s.pointer("/deploy/replicas"))
            .map(crate::scalar)
            .transpose()?
            .as_deref()
            .unwrap_or("1")
            .parse::<u32>()
            .ok()
            .filter(|n| *n <= 128)
            .ok_or("expected 0–128 replicas")?;
        if let Some(custom_name) = &request.name {
            identifier(custom_name)?;
        }
        if replicas > 1 && request.name.is_some() {
            return Err("cannot scale container_name".into());
        }
        let pull_policy = s
            .get("pull_policy")
            .map(text)
            .transpose()?
            .unwrap_or("missing");
        if !matches!(
            pull_policy,
            "missing" | "if_not_present" | "always" | "never" | "build"
        ) || (pull_policy == "build" && build.is_none())
        {
            return Err("invalid or unsupported pull_policy".into());
        }
        Ok(Self {
            name: name.into(),
            request,
            replicas,
            completion_required: false,
            build,
            explicit_image: s.get("image").is_some(),
            pull_policy: pull_policy.into(),
            platform: platform.map(String::from),
            update_config,
        })
    }
}
