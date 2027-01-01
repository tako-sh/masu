use crate::{
    Environment, Metadata, Result, Value, array, environment::interpolate, identifier, map, read,
    read_env_file, scalar, text,
};
use serde_json::{Map, json};
use serde_yaml_ng::Value as Yaml;
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

/// All vendor fields on a mapping, including null markers and nested data.
pub fn extensions(value: &Value) -> impl Iterator<Item = (&str, &Value)> {
    value
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(k, _)| k.starts_with("x-"))
        .map(|(k, v)| (k.as_str(), v))
}

/// An authored document. Original text retains comments, anchors and tags.
/// The JSON view expands YAML merges but does not interpolate variables.
pub struct ComposeFile {
    source: String,
    value: Value,
    replacements: BTreeSet<Vec<String>>,
}

impl ComposeFile {
    pub fn read(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        Self::parse(read(path)?).map_err(|e| format!("{}: {e}", path.display()).into())
    }

    pub fn parse(source: impl Into<String>) -> Result<Self> {
        let source = source.into();
        let mut yaml: Yaml = serde_yaml_ng::from_str(&source).map_err(|e| {
            e.location().map_or_else(
                || "invalid Compose YAML".to_owned(),
                |p| {
                    format!(
                        "invalid Compose YAML at line {}, column {}",
                        p.line(),
                        p.column()
                    )
                },
            )
        })?;
        yaml.apply_merge().map_err(|_| "invalid YAML merge")?;
        let mut replacements = BTreeSet::new();
        let value = decode(yaml, &mut Vec::new(), &mut replacements)?;
        map(&value)?;
        Ok(Self {
            source,
            value,
            replacements,
        })
    }

    pub fn source(&self) -> &str {
        &self.source
    }
    pub fn value(&self) -> &Value {
        &self.value
    }
    /// Take the parsed document without copying it or applying interpolation.
    pub fn into_value(self) -> Value {
        self.value
    }
    /// Inspect the authored document, including inactive services.
    pub fn metadata(&self) -> Metadata<'_> {
        Metadata::new(&self.value)
    }
    pub fn service(&self, name: &str) -> Option<&Value> {
        self.value["services"].get(name)
    }
}

fn decode(
    yaml: Yaml,
    path: &mut Vec<String>,
    replacements: &mut BTreeSet<Vec<String>>,
) -> Result<Value> {
    match yaml {
        Yaml::Tagged(tag) if tag.tag == "override" || tag.tag == "reset" => {
            replacements.insert(path.clone());
            if tag.tag == "reset" {
                // An empty command explicitly clears the image default. A
                // reset restores the default, even when written as !reset [].
                if matches!(path.as_slice(), [root, _, key] if root == "services" && matches!(key.as_str(), "command" | "entrypoint"))
                {
                    return Ok(Value::Null);
                }
                return Ok(match tag.value {
                    Yaml::Sequence(_) => json!([]),
                    Yaml::Mapping(_) => json!({}),
                    _ => Value::Null,
                });
            }
            decode(tag.value, path, replacements)
        }
        Yaml::Tagged(_) => Err("unsupported YAML tag".into()),
        Yaml::Mapping(items) => {
            let mut result = Map::new();
            for (k, v) in items {
                let key = k.as_str().ok_or("expected a string mapping key")?;
                path.push(key.into());
                result.insert(key.into(), decode(v, path, replacements)?);
                path.pop();
            }
            Ok(Value::Object(result))
        }
        Yaml::Sequence(items) => items
            .into_iter()
            .map(|item| decode(item, path, replacements))
            .collect::<Result<_>>()
            .map(Value::Array),
        other => serde_json::to_value(other).map_err(|_| "invalid YAML value".into()),
    }
}

/// File resolution is explicit. The library does not inherit process variables.
pub struct Options {
    pub directory: PathBuf,
    pub name: Option<String>,
    pub environment: Environment,
    pub profiles: Vec<String>,
}

/// A merged, interpolated document. Callers may edit the model (for example,
/// replace port publications) before compiling it into a validated plan.
pub struct Project {
    pub model: Value,
    pub directory: PathBuf,
    #[cfg(feature = "engine")]
    pub(crate) inactive_services: BTreeSet<String>,
    #[cfg(feature = "engine")]
    pub(crate) resource_env: Environment,
    #[cfg(feature = "engine")]
    pub(crate) deferred_env: Option<Environment>,
}

impl Project {
    /// Read a Compose file and resolve its paths relative to its parent directory.
    /// Use [`Options::resolve`] to supply variables, profiles or multiple files.
    pub fn load(path: impl AsRef<Path>) -> Result<Project> {
        let path = path.as_ref();
        Options::new(
            path.parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new(".")),
        )
        .resolve(&[ComposeFile::read(path)?])
    }

    pub fn name(&self) -> Result<&str> {
        text(&self.model["name"])
    }
    pub fn service(&self, name: &str) -> Option<&Value> {
        self.model["services"].get(name)
    }
    /// Inspect the current merged, interpolated model, including caller edits.
    pub fn metadata(&self) -> Metadata<'_> {
        Metadata::new(&self.model)
    }
    #[cfg(feature = "engine")]
    pub fn plan(&self) -> Result<crate::Plan> {
        crate::Plan::new::<&str>(self, None, true)
    }

    /// Compile just this machine's services. With [`crate::Selection::Exact`]
    /// the caller is responsible for satisfying external prerequisites.
    /// Empty assignments are rejected so they can never start the whole project.
    #[cfg(feature = "engine")]
    pub fn plan_for(
        &self,
        names: &[impl AsRef<str>],
        selection: crate::Selection,
    ) -> Result<crate::Plan> {
        crate::Plan::new(self, Some((names, selection)), true)
    }

    /// Validate the model for configuration, image and existing-container
    /// operations without loading mounted secrets, configs or deferred env files.
    /// Reject empty assignments. Use full_operation_plan for the entire project.
    /// This plan cannot be used with up.
    #[cfg(feature = "engine")]
    pub fn operation_plan(&self, names: &[impl AsRef<str>]) -> Result<crate::Plan> {
        crate::Plan::new(self, Some((names, crate::Selection::Exact)), false)
    }

    /// Explicitly target every active service for non-launch operations.
    #[cfg(feature = "engine")]
    pub fn full_operation_plan(&self) -> Result<crate::Plan> {
        crate::Plan::new::<&str>(self, None, false)
    }

    pub fn yaml(&self) -> Result<String> {
        serde_yaml_ng::to_string(&self.model).map_err(|_| "cannot render Compose YAML".into())
    }
}

pub(crate) fn project_name(name: &str) -> Result<()> {
    if !name.starts_with(|c: char| c.is_ascii_alphanumeric())
        || !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-".contains(&b))
        || name.len() > 128
    {
        return Err("invalid project name (expected [a-z0-9][a-z0-9_-]*)".into());
    }
    Ok(())
}

impl Options {
    pub fn new(directory: impl Into<PathBuf>) -> Self {
        Self {
            directory: directory.into(),
            name: None,
            environment: Environment::new(),
            profiles: vec![],
        }
    }

    /// Resolve all active services, including their environment files.
    pub fn resolve(&self, files: &[ComposeFile]) -> Result<Project> {
        self.resolve_inner(files, false)
    }

    /// Keep service env_file references in the model until plan or plan_for.
    /// This lets each machine read only the files for its assigned services.
    /// Interpolation, profile filtering and dependency resolution still see
    /// the full project. The supplied environment stays on the caller's machine.
    #[cfg(feature = "engine")]
    pub fn resolve_deferred(&self, files: &[ComposeFile]) -> Result<Project> {
        self.resolve_inner(files, true)
    }

    fn resolve_inner(&self, files: &[ComposeFile], defer_env: bool) -> Result<Project> {
        let dir = std::path::absolute(&self.directory).map_err(|e| e.to_string())?;
        let mut env = self.environment.clone();
        let name = if let Some(name) = self
            .name
            .as_ref()
            .or_else(|| env.get("COMPOSE_PROJECT_NAME"))
        {
            name.clone()
        } else if let Some(value) = files.iter().rev().find_map(|f| f.value.get("name")) {
            let mut v = value.clone();
            interpolate(&mut v, &env)?;
            text(&v)?.into()
        } else {
            let base = dir.file_name().and_then(|v| v.to_str()).unwrap_or_default();
            base.to_ascii_lowercase()
                .replace(
                    |c: char| !c.is_ascii_alphanumeric() && !matches!(c, '-' | '_'),
                    "",
                )
                .trim_start_matches(['-', '_'])
                .to_owned()
        };
        project_name(&name)?;
        env.insert("COMPOSE_PROJECT_NAME".into(), name.clone());
        let mut model = json!({});
        for file in files {
            let mut overlay = file.value.clone();
            interpolate(&mut overlay, &env)?;
            if let Some(services) = overlay.get_mut("services") {
                for (key, service) in services
                    .as_object_mut()
                    .ok_or("expected a services mapping")?
                {
                    identifier(key)?;
                    normalize(service, &dir, &env).map_err(|e| format!("services.{key}: {e}"))?;
                }
            }
            merge(&mut model, overlay, &mut Vec::new(), &file.replacements);
        }
        model["name"] = json!(name);
        let services = model["services"]
            .as_object_mut()
            .ok_or("missing Compose services")?;
        let mut excluded = BTreeSet::new();
        let mut default_network = false;
        for (key, s) in services.iter_mut() {
            let profiles = array(&s["profiles"])?;
            if !profiles.is_empty()
                && !profiles.iter().any(|p| {
                    self.profiles
                        .iter()
                        .any(|active| active == "*" || p == active)
                })
            {
                excluded.insert(key.clone());
                continue;
            }
            // Fill defaults once. An override of one dependency field must
            // preserve the other fields inherited from earlier files.
            if let Some(deps) = s.get_mut("depends_on").and_then(Value::as_object_mut) {
                for options in deps.values_mut() {
                    if options["condition"].is_null() {
                        options["condition"] = json!("service_started");
                    }
                    if options["required"].is_null() {
                        options["required"] = json!(true);
                    }
                }
            }
            if !defer_env {
                service_env(s, &dir, &env).map_err(|e| format!("services.{key}: {e}"))?;
            }
            if (s["networks"].is_null() || s["networks"].as_object().is_some_and(Map::is_empty))
                && s["network_mode"].is_null()
            {
                s["networks"] = json!({"default": {}});
            }
            default_network |= s["networks"].get("default").is_some();
            if let Some(build) = s.get_mut("build").filter(|b| b.is_object()) {
                let path = build["context"].as_str().unwrap_or(".");
                if path.contains("://") || path.starts_with("git@") {
                    return Err("remote build contexts are unsupported".into());
                }
                build["context"] =
                    json!(std::path::absolute(dir.join(path)).map_err(|e| e.to_string())?);
                if build.get("dockerfile").is_none() && build.get("dockerfile_inline").is_none() {
                    build["dockerfile"] = json!("Dockerfile");
                }
            }
        }
        for key in &excluded {
            services.remove(key);
        }
        for kind in ["volumes", "networks", "secrets", "configs"] {
            if let Some(resources) = model.get_mut(kind) {
                for (key, resource) in resources
                    .as_object_mut()
                    .ok_or_else(|| format!("expected {kind} mapping"))?
                {
                    identifier(key)?;
                    if resource.is_null() {
                        *resource = json!({});
                    }
                    map(resource)?;
                }
            }
        }
        if default_network && model["networks"]["default"].is_null() {
            model["networks"]["default"] = json!({});
        }
        #[cfg(feature = "engine")]
        let resource_env = ["secrets", "configs"]
            .iter()
            .flat_map(|kind| model[kind].as_object().into_iter().flatten())
            .filter_map(|(_, v)| v["environment"].as_str())
            .filter_map(|k| env.get(k).map(|v| (k.into(), v.clone())))
            .collect();
        Ok(Project {
            model,
            directory: dir,
            #[cfg(feature = "engine")]
            inactive_services: excluded,
            #[cfg(feature = "engine")]
            resource_env,
            #[cfg(feature = "engine")]
            deferred_env: defer_env.then_some(env),
        })
    }
}

fn merge(
    base: &mut Value,
    overlay: Value,
    path: &mut Vec<String>,
    replace: &BTreeSet<Vec<String>>,
) {
    if !replace.contains(path) {
        let field = path.last().map(String::as_str).unwrap_or_default();
        if let (Some(map), Value::Object(_)) = (base.as_object_mut(), &overlay)
            && let Value::Object(values) = overlay
        {
            for (key, v) in values {
                path.push(key.clone());
                merge(map.entry(key).or_insert(Value::Null), v, path, replace);
                path.pop();
            }
            return;
        }
        if !matches!(field, "command" | "entrypoint" | "test")
            && let (Some(list), Value::Array(_)) = (base.as_array_mut(), &overlay)
            && let Value::Array(values) = overlay
        {
            let identity: &[&str] = match field {
                "volumes" | "secrets" | "configs" => &["target"],
                "ports" if matches!(path.as_slice(), [root, _, _] if root == "services") => {
                    &["host_ip", "target", "published", "protocol"]
                }
                _ => &[],
            };
            for item in values {
                if !identity.is_empty()
                    && let Some(idx) = list
                        .iter()
                        .position(|prev| identity.iter().all(|&key| prev[key] == item[key]))
                {
                    list[idx] = item;
                } else if !matches!(field, "ports" | "expose" | "cap_drop") || !list.contains(&item)
                {
                    list.push(item);
                }
            }
            return;
        }
    }
    *base = overlay;
}

fn properties(value: &Value, inherit: Option<&Environment>) -> Result<Value> {
    let mut result = Map::new();
    let mut insert = |k: &str, v: Option<String>| -> Result<()> {
        if k.is_empty() || k.contains(['=', '\0']) {
            return Err("invalid property name".into());
        }
        let v = v.or_else(|| inherit.and_then(|e| e.get(k).cloned()));
        result.insert(
            k.into(),
            if inherit.is_none() {
                json!(v.unwrap_or_default())
            } else {
                json!(v)
            },
        );
        Ok(())
    };
    if let Some(items) = value.as_array() {
        for item in items {
            let line = text(item)?;
            let (k, v) = line
                .split_once('=')
                .map_or((line, None), |(k, v)| (k, Some(v.into())));
            insert(k, v)?;
        }
    } else {
        for (k, v) in map(value)? {
            insert(k, if v.is_null() { None } else { Some(scalar(v)?) })?;
        }
    }
    Ok(Value::Object(result))
}

pub(crate) fn service_env(s: &mut Value, dir: &Path, env: &Environment) -> Result<()> {
    let Some(files) = s
        .as_object_mut()
        .ok_or("invalid service")?
        .remove("env_file")
    else {
        return Ok(());
    };
    let mut entries = Environment::new();
    for file in array(&files)? {
        let path = if file.is_object() {
            crate::keys(file, &["path", "required"])?;
            dir.join(text(&file["path"])?)
        } else {
            dir.join(text(file)?)
        };
        if file["required"] == false && !path.try_exists().map_err(|e| e.to_string())? {
            continue;
        }
        let mut scope = entries.clone();
        scope.extend(env.clone());
        entries.extend(read_env_file(path, &scope)?);
    }
    let mut entries: Map<_, _> = entries
        .into_iter()
        .map(|(k, v)| (k, Value::String(v)))
        .collect();
    if let Some(values) = s["environment"].as_object() {
        entries.extend(values.clone());
    }
    s["environment"] = Value::Object(entries);
    Ok(())
}

fn normalize(s: &mut Value, dir: &Path, env: &Environment) -> Result<()> {
    map(s)?;
    for field in ["environment", "labels"] {
        if let Some(v) = s.get_mut(field) {
            *v = properties(v, (field == "environment").then_some(env))?;
        }
    }
    if let Some(build) = s.get_mut("build") {
        if build.is_string() {
            *build = json!({"context":build});
        }
        map(build)?;
        if build.get("context").is_some_and(|v| !v.is_string()) {
            return Err("invalid build context".into());
        }
        for field in ["labels", "additional_contexts"] {
            if let Some(v) = build.get_mut(field) {
                *v = properties(v, None)?;
            }
        }
        if let Some(secrets) = build.get_mut("secrets") {
            for secret in secrets
                .as_array_mut()
                .ok_or("expected list of build secrets")?
            {
                if secret.is_string() {
                    *secret = json!({"source":secret});
                }
                if secret.get("target").is_none() {
                    let source = text(&secret["source"])?;
                    secret["target"] = json!(source);
                }
            }
        }
        if let Some(args) = build.get_mut("args") {
            *args = properties(args, Some(env))?;
        }
    }
    if let Some(v) = s.get_mut("env_file").filter(|v| !v.is_array()) {
        *v = json!([v]);
    }
    for field in ["command", "entrypoint"] {
        if let Some(cmd) = s.get_mut(field) {
            if let Some(line) = cmd.as_str() {
                *cmd = json!(shlex::split(line).ok_or("invalid command quoting")?);
            } else if let Some(items) = cmd.as_array_mut() {
                for item in items {
                    *item = Value::String(scalar(item)?);
                }
            }
        }
    }
    for field in ["networks", "depends_on"] {
        if let Some(entries) = s.get_mut(field) {
            if let Some(list) = entries.as_array() {
                let mut names = Map::new();
                for name in list {
                    names.insert(text(name)?.into(), json!({}));
                }
                *entries = Value::Object(names);
            }
            for (key, options) in entries
                .as_object_mut()
                .ok_or("expected a mapping or list")?
            {
                identifier(key)?;
                if options.is_null() {
                    *options = json!({});
                }
                map(options)?;
            }
        }
    }
    if let Some(test) = s
        .pointer_mut("/healthcheck/test")
        .and_then(Value::as_array_mut)
    {
        for arg in test {
            *arg = Value::String(scalar(arg)?);
        }
    }
    if let Some(v) = s.get_mut("ports") {
        let mut ports = vec![];
        for p in array(v)? {
            ports.extend(normalize_port(p)?);
        }
        *v = Value::Array(ports);
    }
    for kind in ["volumes", "secrets", "configs"] {
        let Some(mounts) = s.get_mut(kind) else {
            continue;
        };
        for mount in mounts.as_array_mut().ok_or("expected a mount list")? {
            if kind == "volumes" {
                if let Some(raw) = mount.as_str() {
                    let mut parts = raw.split(':');
                    let source = parts.next().unwrap();
                    let Some(target) = parts.next() else {
                        // Preserve the mount target for merging. The engine
                        // rejects anonymous volumes only for planned services.
                        *mount = json!({"type":"volume","target":source});
                        continue;
                    };
                    let ro = match (parts.next(), parts.next()) {
                        (Some("ro"), None) => true,
                        (None | Some("rw"), None) => false,
                        _ => return Err("unsupported volume options".into()),
                    };
                    let ty = if source.starts_with(['/', '.']) {
                        "bind"
                    } else {
                        "volume"
                    };
                    *mount = json!({"type":ty,"source":source,"target":target,"read_only":ro});
                }
                if mount["type"] == "bind" {
                    mount["source"] = json!(dir.join(text(&mount["source"])?));
                }
            } else {
                if mount.is_string() {
                    *mount = json!({"source":mount});
                }
                let key = text(&mount["source"])?;
                identifier(key)?;
                let target = mount.get("target").map(text).transpose()?.unwrap_or(key);
                let prefix = if kind == "secrets" {
                    "/run/secrets"
                } else {
                    "/"
                };
                mount["target"] = json!(Path::new(prefix).join(target));
            }
        }
    }
    Ok(())
}

fn range(s: &str) -> Result<std::ops::RangeInclusive<u16>> {
    let (first, last) = s.split_once('-').unwrap_or((s, s));
    let first = first.parse().map_err(|_| "invalid port")?;
    let last = last.parse().map_err(|_| "invalid port")?;
    if first > last || last - first >= 1024 {
        return Err("invalid port range".into());
    }
    Ok(first..=last)
}

fn normalize_port(port: &Value) -> Result<Vec<Value>> {
    let mut value = if port.is_object() {
        port.clone()
    } else {
        let spec = scalar(port)?;
        let (address, protocol) = spec.split_once('/').unwrap_or((&spec, "tcp"));
        let mut parts = address.rsplitn(3, ':');
        let target = parts.next().unwrap();
        let mut v = json!({"target":target, "protocol":protocol});
        if let Some(p) = parts.next().filter(|p| !p.is_empty()) {
            v["published"] = json!(p);
        }
        if let Some(ip) = parts.next() {
            v["host_ip"] = json!(ip);
        }
        v
    };
    if value["protocol"].is_null() {
        value["protocol"] = json!("tcp");
    }
    if value["mode"].is_null() {
        value["mode"] = json!("ingress");
    }
    let targets = range(&scalar(&value["target"])?)?;
    let published = value
        .get("published")
        .map(scalar)
        .transpose()?
        .map(|p| range(&p))
        .transpose()?;
    if *targets.start() == 0 || published.as_ref().is_some_and(|p| p.len() != targets.len()) {
        return Err("invalid port mapping".into());
    }
    Ok(targets
        .enumerate()
        .map(|(i, target)| {
            let mut v = value.clone();
            v["target"] = json!(target);
            if let Some(ref hosts) = published {
                v["published"] = json!((hosts.start() + i as u16).to_string());
            }
            v
        })
        .collect())
}
