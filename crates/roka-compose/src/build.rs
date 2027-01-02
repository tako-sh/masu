//! Compose build inputs are independent of runtime service dependencies.
use crate::{Environment, Plan, Project, Result, Value, array, flag, identifier, keys, map, text};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read,
    path::PathBuf,
};

#[derive(Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Build {
    pub context: PathBuf,
    pub dockerfile: Option<PathBuf>,
    #[serde(default)]
    pub dockerfile_inline: Option<String>,
    pub target: Option<String>,
    pub args: Environment,
    pub no_cache: bool,
    pub pull: bool,
    pub network: String,
    #[serde(default)]
    pub labels: Environment,
    #[serde(default)]
    pub platforms: Vec<String>,
    #[serde(default)]
    pub additional_contexts: BTreeMap<String, PathBuf>,
    #[serde(default)]
    pub service_contexts: BTreeMap<String, String>,
    #[serde(default)]
    pub secrets: BTreeMap<String, BuildSecret>,
}

/// File paths resolve on the build machine. Environment values come only from
/// Options and never enter a serialized plan. Rebind them after deserialization.
#[derive(Clone, Serialize, Deserialize)]
pub enum BuildSecret {
    File(PathBuf),
    /// Explicitly include bytes in a private transport, e.g. to a local VM.
    Bytes(Vec<u8>),
    Environment {
        name: String,
        #[serde(skip)]
        value: Option<String>,
    },
}

impl BuildSecret {
    /// Read just this secret for a build or private transport.
    pub fn read(&self) -> Result<Vec<u8>> {
        const MAX: u64 = 16 << 20;
        let bytes = match self {
            Self::Bytes(bytes) => bytes.clone(),
            Self::File(path) => {
                if !path
                    .metadata()
                    .map_err(|e| format!("opening build secret: {e}"))?
                    .is_file()
                {
                    return Err("expected a regular build secret file".into());
                }
                let mut bytes = Vec::new();
                let f =
                    std::fs::File::open(path).map_err(|e| format!("opening build secret: {e}"))?;
                if !f.metadata().is_ok_and(|m| m.is_file()) {
                    return Err("expected a regular build secret file".into());
                }
                f.take(MAX + 1)
                    .read_to_end(&mut bytes)
                    .map_err(|e| e.to_string())?;
                bytes
            }
            Self::Environment { value, .. } => value
                .as_ref()
                .ok_or("missing build secret environment value")?
                .as_bytes()
                .to_vec(),
        };
        if bytes.len() as u64 > MAX {
            return Err("build secret exceeds 16 MiB".into());
        }
        Ok(bytes)
    }
}

pub(crate) fn architecture(platform: &str) -> Result<&'static str> {
    match platform {
        "linux/amd64" | "linux/x86_64" | "linux/amd64/v1" => Ok("amd64"),
        "linux/arm64" | "linux/aarch64" | "linux/arm64/v8" => Ok("arm64"),
        _ => Err(format!("unsupported build platform '{platform}'").into()),
    }
}

impl Build {
    /// Build the default Dockerfile in a local context using Compose defaults.
    pub fn new(context: impl Into<PathBuf>) -> Self {
        Self {
            context: context.into(),
            dockerfile: None,
            dockerfile_inline: None,
            target: None,
            args: Environment::new(),
            no_cache: false,
            pull: false,
            network: "default".into(),
            labels: Environment::new(),
            platforms: Vec::new(),
            additional_contexts: BTreeMap::new(),
            service_contexts: BTreeMap::new(),
            secrets: BTreeMap::new(),
        }
    }

    pub(crate) fn parse(project: &Project, spec: &Value, platform: Option<&str>) -> Result<Self> {
        keys(
            spec,
            &[
                "context",
                "dockerfile",
                "dockerfile_inline",
                "target",
                "args",
                "labels",
                "additional_contexts",
                "secrets",
                "platforms",
                "no_cache",
                "pull",
                "network",
            ],
        )?;
        if spec.get("dockerfile").is_some() && spec.get("dockerfile_inline").is_some() {
            return Err("choose either dockerfile or dockerfile_inline".into());
        }
        let mut additional_contexts = BTreeMap::new();
        let mut service_contexts = BTreeMap::new();
        if let Some(values) = spec.get("additional_contexts") {
            for (key, value) in map(values)? {
                identifier(key)?;
                let path = text(value)?;
                if let Some(name) = path.strip_prefix("service:") {
                    identifier(name)?;
                    service_contexts.insert(key.clone(), name.into());
                } else {
                    if path.is_empty() || path.contains("://") || path.starts_with("git@") {
                        return Err(
                            "expected local directory or service:NAME for additional context"
                                .into(),
                        );
                    }
                    additional_contexts.insert(key.clone(), project.directory.join(path));
                }
            }
        }
        let mut secrets = BTreeMap::new();
        for item in array(&spec["secrets"])? {
            let source = text(&item["source"])?;
            keys(item, &["source", "target"])?;
            let target = text(&item["target"])?;
            identifier(target)?;
            let def = project.model["secrets"]
                .get(source)
                .ok_or_else(|| format!("undefined build secret '{source}'"))?;
            keys(def, &["file", "environment"])?;
            let secret = match (def.get("file"), def.get("environment")) {
                (Some(path), None) => BuildSecret::File(project.directory.join(text(path)?)),
                (None, Some(key)) => {
                    let name = text(key)?;
                    BuildSecret::Environment {
                        name: name.into(),
                        value: project.resource_env.get(name).cloned(),
                    }
                }
                _ => {
                    return Err(
                        "build secret requires exactly one file or environment source".into(),
                    );
                }
            };
            if secrets.insert(target.to_owned(), secret).is_some() {
                return Err(format!("duplicate build secret target '{target}'").into());
            }
        }
        let mut platforms = Vec::new();
        let mut seen = BTreeSet::new();
        for value in array(&spec["platforms"])? {
            let raw = text(value)?;
            if !seen.insert(architecture(raw)?) {
                return Err(format!("duplicate build platform '{raw}'").into());
            }
            platforms.push(raw.to_owned());
        }
        if let Some(target) = platform
            && !seen.is_empty()
            && !seen.contains(architecture(target)?)
        {
            return Err("service platform must be in build.platforms".into());
        }
        let properties = |key: &str| -> Result<Environment> {
            let mut result = Environment::new();
            if let Some(values) = spec.get(key) {
                for (name, v) in map(values)? {
                    if !v.is_null() {
                        result.insert(name.clone(), text(v)?.into());
                    }
                }
            }
            Ok(result)
        };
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
            dockerfile_inline: spec
                .get("dockerfile_inline")
                .map(text)
                .transpose()?
                .map(String::from),
            target: spec.get("target").map(text).transpose()?.map(String::from),
            args: properties("args")?,
            labels: properties("labels")?,
            network: network.into(),
            pull: flag(spec, "pull")?,
            no_cache: flag(spec, "no_cache")?,
            platforms,
            secrets,
            additional_contexts,
            service_contexts,
        })
    }
}

impl Plan {
    pub(crate) fn collect_build_inputs(&mut self, project: &Project) -> Result<()> {
        let mut pending: Vec<_> = self
            .services
            .iter()
            .filter_map(|s| s.build.as_ref())
            .flat_map(|b| b.service_contexts.values().cloned())
            .collect();
        while let Some(name) = pending.pop() {
            if self.service(&name).is_some() || self.build_inputs.contains_key(&name) {
                continue;
            }
            let def = &project.model["services"][&name];
            let spec = def
                .get("build")
                .ok_or_else(|| format!("missing build for service context '{name}'"))?;
            let build = Build::parse(project, spec, def["platform"].as_str())?;
            pending.extend(build.service_contexts.values().cloned());
            self.build_inputs.insert(name, build);
        }
        let names = self
            .services
            .iter()
            .filter(|s| s.build.is_some())
            .map(|s| s.name.as_str());
        self.build_order(names)?;
        Ok(())
    }

    /// Build-only inputs are never added to the set of services to start.
    pub fn build_spec(&self, name: &str) -> Option<&Build> {
        self.service(name)
            .and_then(|s| s.build.as_ref())
            .or_else(|| self.build_inputs.get(name))
    }

    /// Resolve service: references without changing the runtime dependency graph.
    pub fn build_order<'a>(
        &'a self,
        targets: impl IntoIterator<Item = &'a str>,
    ) -> Result<Vec<&'a str>> {
        let mut order = Vec::new();
        let mut active = BTreeSet::new();
        let mut done = BTreeSet::new();
        let mut stack: Vec<_> = targets.into_iter().map(|s| (s, false)).collect();
        stack.reverse();
        while let Some((name, visited)) = stack.pop() {
            if visited {
                active.remove(name);
                done.insert(name);
                order.push(name);
            } else if !done.contains(name) {
                if !active.insert(name) {
                    return Err(format!("cycle in service build contexts at '{name}'").into());
                }
                let build = self
                    .build_spec(name)
                    .ok_or_else(|| format!("missing build for service context '{name}'"))?;
                stack.push((name, true));
                stack.extend(
                    build
                        .service_contexts
                        .values()
                        .rev()
                        .map(|s| (s.as_str(), false)),
                );
            }
        }
        Ok(order)
    }
}
