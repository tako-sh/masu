//! Compile a resolved document into project-scoped service requests.
//! Extensions never participate in runtime fingerprints or ownership labels.
use crate::{
    Environment, Project, Result, Value, identifier, keys, map, model::project_name, service, text,
};
use roka_oci::service::Service;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};

pub(crate) const PROJECT: &str = "com.docker.compose.project";
pub(crate) const SERVICE: &str = "com.docker.compose.service";
pub(crate) const OWNER: &str = "sh.roka.compose";

#[derive(Clone, Serialize, Deserialize)]
pub struct Build {
    pub context: PathBuf,
    pub dockerfile: Option<PathBuf>,
    pub target: Option<String>,
    pub args: Environment,
    pub no_cache: bool,
    pub pull: bool,
    pub network: String,
}

impl Build {
    fn parse(spec: &Value) -> Result<Self> {
        keys(
            spec,
            &[
                "context",
                "dockerfile",
                "target",
                "args",
                "no_cache",
                "pull",
                "network",
            ],
        )?;
        let mut args = Environment::new();
        if let Some(values) = spec.get("args") {
            for (name, v) in map(values)? {
                if !v.is_null() {
                    args.insert(name.clone(), text(v)?.into());
                }
            }
        }
        let network = spec
            .get("network")
            .map(text)
            .transpose()?
            .unwrap_or("default");
        if !matches!(network, "default" | "none") {
            return Err("unsupported build network".into());
        }
        Ok(Self {
            context: text(&spec["context"])?.into(),
            dockerfile: spec
                .get("dockerfile")
                .map(text)
                .transpose()?
                .map(PathBuf::from),
            target: spec.get("target").map(text).transpose()?.map(String::from),
            args,
            network: network.into(),
            pull: flag(spec, "pull")?,
            no_cache: flag(spec, "no_cache")?,
        })
    }
}

pub(crate) fn flag(v: &Value, key: &str) -> Result<bool> {
    match v.get(key) {
        None | Some(Value::Bool(false)) => Ok(false),
        Some(Value::Bool(true)) => Ok(true),
        Some(Value::String(s)) if s == "true" || s == "false" => Ok(s == "true"),
        _ => Err(format!("expected boolean '{key}'")),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Condition {
    Started,
    Healthy,
    Completed,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct PlannedService {
    pub name: String,
    /// Template with an image reference. The engine pins a concrete image and
    /// assigns each replica its own name immediately before launch.
    pub request: Service,
    pub replicas: u32,
    pub dependencies: BTreeMap<String, Condition>,
    /// Another service requires this one to exit successfully.
    pub completion_required: bool,
    pub build: Option<Build>,
    pub pull_policy: String,
    pub platform: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Plan {
    pub name: String,
    /// Dependency order, with deterministic tie breaking.
    pub services: Vec<PlannedService>,
    pub volumes: Vec<String>,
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
    pub(crate) fn new(project: &Project) -> Result<Self> {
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
                        return Err(format!("unsupported {kind}.{key} driver"));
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
        let mut pending = BTreeMap::new();
        let mut jobs = BTreeSet::new();
        let mut names = BTreeSet::new();
        let mut published = BTreeSet::new();
        for (key, s) in definitions {
            identifier(key)?;
            let entry =
                PlannedService::new(project, key, s).map_err(|e| format!("services.{key}: {e}"))?;
            for (dependency, condition) in &entry.dependencies {
                if *condition == Condition::Completed {
                    jobs.insert(dependency.clone());
                }
            }
            for index in 1..=entry.replicas {
                if !names.insert(entry.container_name(name, index)) {
                    return Err(format!("duplicate container name for {key}"));
                }
                for host in entry.request.ports.iter().filter_map(|p| p.host) {
                    if !published.insert(host) {
                        return Err(format!("duplicate published port {host}"));
                    }
                }
            }
            pending.insert(key.clone(), entry);
        }
        for service in pending.values().filter(|s| s.replicas > 0) {
            for dep in service.dependencies.keys() {
                if pending[dep].replicas == 0 {
                    return Err(format!("dependency {dep} has no replicas"));
                }
            }
        }
        let mut services = vec![];
        let mut ready = BTreeSet::new();
        while !pending.is_empty() {
            let next = pending
                .iter()
                .find(|(_, s)| s.dependencies.keys().all(|n| ready.contains(n)))
                .map(|(name, _)| name.clone())
                .ok_or_else(|| {
                    format!(
                        "dependency cycle involving {}",
                        pending.keys().cloned().collect::<Vec<_>>().join(", ")
                    )
                })?;
            let mut s = pending.remove(&next).unwrap();
            s.completion_required = jobs.contains(&next);
            // Only native Linux offers a user manager for durable job records.
            // In the Mac VM observe the exit of an ordinary non-restarting task.
            s.request.job = s.completion_required && cfg!(target_os = "linux");
            if s.completion_required && s.request.restart.is_some() {
                return Err(format!("job {next} cannot restart"));
            }
            ready.insert(next);
            services.push(s);
        }
        Ok(Self {
            name: name.into(),
            services,
            volumes,
            declared: definitions
                .keys()
                .chain(&project.inactive_services)
                .cloned()
                .collect(),
        })
    }

    /// Restrict startup to requested services and their transitive prerequisites.
    pub fn select(&mut self, names: &[String], dependencies: bool) -> Result<()> {
        if names.is_empty() {
            return Ok(());
        }
        let mut selected: BTreeSet<_> = names.iter().cloned().collect();
        for name in names {
            if !self.services.iter().any(|s| s.name == *name) {
                return Err(format!("unknown service '{name}'"));
            }
        }
        if dependencies {
            for service in self.services.iter().rev() {
                if selected.contains(&service.name) {
                    selected.extend(service.dependencies.keys().cloned());
                }
            }
        }
        self.services.retain(|s| selected.contains(&s.name));
        if !dependencies {
            for s in &mut self.services {
                s.dependencies.retain(|name, _| selected.contains(name));
            }
        }
        Ok(())
    }
}

impl PlannedService {
    pub(crate) fn container_name(&self, project: &str, index: u32) -> String {
        self.request
            .name
            .clone()
            .unwrap_or_else(|| format!("{project}-{}-{index}", self.name))
    }

    fn new(project: &Project, name: &str, s: &Value) -> Result<Self> {
        let build = s.get("build").map(Build::parse).transpose()?;
        let image = match s.get("image") {
            Some(value) => text(value)?.to_owned(),
            None if build.is_some() => format!("{}-{}", project.name()?, name.to_lowercase()),
            None => return Err("expected image or build".into()),
        };
        if image.is_empty() {
            return Err("empty image".into());
        }
        let request = service::create(project, name, s, &image)?;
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
        let mut dependencies = BTreeMap::new();
        if let Some(deps) = s.get("depends_on") {
            for (dep, v) in map(deps)? {
                keys(v, &["condition", "required", "restart"])?;
                if flag(v, "restart")? {
                    return Err("depends_on.restart is unsupported".into());
                }
                if project.service(dep).is_none() {
                    if v["required"] == false {
                        continue;
                    }
                    return Err(format!("undefined dependency '{dep}'"));
                }
                let condition = match text(&v["condition"])? {
                    "service_started" => Condition::Started,
                    "service_healthy" => Condition::Healthy,
                    "service_completed_successfully" => Condition::Completed,
                    _ => return Err("invalid depends_on condition".into()),
                };
                dependencies.insert(dep.clone(), condition);
            }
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
            dependencies,
            completion_required: false,
            build,
            pull_policy: pull_policy.into(),
            platform: s.get("platform").map(text).transpose()?.map(String::from),
        })
    }
}
