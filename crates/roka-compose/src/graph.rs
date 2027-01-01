//! Dependency metadata is independent of service payloads and placement.
use crate::{Project, Result, Value, flag, identifier, keys, map, text};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Which services to include when planning a subset of a project.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Selection {
    /// Launch only the named services. The caller handles external dependencies.
    Exact,
    /// Include all active transitive prerequisites in dependency order.
    WithDependencies,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Condition {
    Started,
    Healthy,
    Completed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dependency {
    pub condition: Condition,
    pub required: bool,
    pub restart: bool,
}

impl Dependency {
    fn parse(options: &Value) -> Result<Self> {
        if !options.is_null() {
            keys(options, &["condition", "required", "restart"])?;
        }
        let condition = match options.get("condition").map(text).transpose()? {
            None | Some("service_started") => Condition::Started,
            Some("service_healthy") => Condition::Healthy,
            Some("service_completed_successfully") => Condition::Completed,
            _ => return Err("invalid depends_on condition".into()),
        };
        Ok(Self {
            condition,
            required: options.get("required").is_none() || flag(options, "required")?,
            restart: flag(options, "restart")?,
        })
    }
}

type Edges = BTreeMap<String, BTreeMap<String, Dependency>>;

/// All active services, including isolated services, in dependency order.
/// Only names and dependency settings are stored, never service configuration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct DependencyGraph {
    #[serde(skip)]
    order: Vec<String>,
    edges: Edges,
}

// Order is derived. Check the graph again when crossing the VM boundary.
impl<'de> Deserialize<'de> for DependencyGraph {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        Self::from_edges(Edges::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

impl Project {
    /// Read the graph after merging files and applying profiles.
    pub fn dependency_graph(&self) -> Result<DependencyGraph> {
        DependencyGraph::from_model(&self.model)
    }
}

impl DependencyGraph {
    /// Read either form of depends_on from an already prepared Compose model.
    /// This does not interpolate variables, filter profiles or open files.
    pub fn from_model(model: &Value) -> Result<Self> {
        let services = map(&model["services"])?;
        let mut edges = BTreeMap::new();
        for (name, service) in services {
            let mut deps = BTreeMap::new();
            let mut add = |target: &str, options: &Value| -> Result<()> {
                let dep = Dependency::parse(options)
                    .map_err(|e| format!("services.{name}.depends_on.{target}: {e}"))?;
                deps.insert(target.to_owned(), dep);
                Ok(())
            };
            match &service["depends_on"] {
                Value::Null => {}
                Value::Array(list) => {
                    for target in list {
                        add(text(target)?, &Value::Null)?;
                    }
                }
                entries => {
                    for (target, options) in map(entries)? {
                        add(target, options)?;
                    }
                }
            }
            edges.insert(name.clone(), deps);
        }

        Self::from_edges(edges)
    }

    fn from_edges(edges: Edges) -> Result<Self> {
        // Choose the first ready service by name, independent of YAML order.
        let mut pending = BTreeMap::new();
        let mut dependents = BTreeMap::<_, Vec<_>>::new();
        let mut ready = BTreeSet::new();
        for (name, deps) in &edges {
            identifier(name)?;
            let mut count = 0;
            for (target, dep) in deps {
                identifier(target)?;
                if edges.contains_key(target) {
                    dependents.entry(target).or_default().push(name);
                    count += 1;
                } else if dep.required {
                    return Err(format!("services.{name}: undefined dependency '{target}'").into());
                }
            }
            if count == 0 {
                ready.insert(name);
            } else {
                pending.insert(name, count);
            }
        }
        let mut order = Vec::with_capacity(edges.len());
        while let Some(name) = ready.pop_first() {
            order.push(name.clone());
            for dependent in dependents.remove(name).unwrap_or_default() {
                let count = pending.get_mut(dependent).unwrap();
                *count -= 1;
                if *count == 0 {
                    pending.remove(dependent);
                    ready.insert(dependent);
                }
            }
        }
        if !pending.is_empty() {
            let names = pending.keys().map(|n| n.as_str()).collect::<Vec<_>>();
            return Err(format!("dependency cycle involving {}", names.join(", ")).into());
        }
        Ok(Self { order, edges })
    }

    pub fn order(&self) -> &[String] {
        &self.order
    }

    /// Includes optional references to absent services. These do not affect ordering.
    pub fn dependencies(&self, service: &str) -> Option<&BTreeMap<String, Dependency>> {
        self.edges.get(service)
    }

    /// Direct edges from a local selection to other active services.
    /// Each item is (consumer, prerequisite, settings). Pass the result of
    /// select to inspect a placement without compiling any containers.
    pub fn external_dependencies<'a>(
        &'a self,
        services: impl IntoIterator<Item = &'a str>,
    ) -> impl Iterator<Item = (&'a str, &'a str, &'a Dependency)> {
        let local: BTreeSet<_> = services.into_iter().collect();
        self.order
            .iter()
            .flat_map(|name| {
                self.edges[name]
                    .iter()
                    .map(|(target, dep)| (name.as_str(), target.as_str(), dep))
            })
            .filter(move |(name, target, _)| {
                local.contains(name) && !local.contains(target) && self.edges.contains_key(*target)
            })
    }

    /// Select services in startup order, optionally including transitive dependencies.
    /// An empty selection always stays empty.
    pub fn select(&self, names: &[impl AsRef<str>], selection: Selection) -> Result<Vec<&str>> {
        let mut selected = BTreeSet::new();
        for name in names {
            let name = name.as_ref();
            if !self.edges.contains_key(name) {
                return Err(format!("unknown service '{name}'").into());
            }
            selected.insert(name);
        }
        if selection == Selection::WithDependencies {
            for name in self.order.iter().rev() {
                if selected.contains(name.as_str()) {
                    selected.extend(self.edges[name].keys().map(String::as_str));
                }
            }
        }
        Ok(self
            .order
            .iter()
            .map(String::as_str)
            .filter(|n| selected.contains(n))
            .collect())
    }
}
