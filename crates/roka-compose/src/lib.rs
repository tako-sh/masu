//! Read Compose YAML, resolve a project and run it with Roka.
//!
//! Parsing a file does not read the environment, open referenced files or require
//! a supervisor. Extensions are data for the caller, never runtime instructions.
//!
//! ```rust
//! use roka_compose::{ComposeFile, Options};
//! let file = ComposeFile::parse("services:\n  api:\n    image: example\n    x-owner: team\n")?;
//! assert_eq!(file.service("api").unwrap()["x-owner"], "team");
//! let project = Options::new(".").resolve(&[file])?;
//! assert_eq!(project.service("api").unwrap()["image"], "example");
//! # Ok::<(), roka_compose::Error>(())
//! ```
//!
//! Use [`ComposeFile::metadata`] to read application-specific structs with Serde.
//! Disable default features to omit the engine, builder and runtime dependencies.
#[cfg(feature = "engine")]
mod build;
mod environment;
mod graph;
mod metadata;
mod model;
#[cfg(feature = "engine")]
mod plan;
#[cfg(all(feature = "engine", target_os = "linux"))]
mod runtime;
#[cfg(feature = "engine")]
mod service;

#[cfg(feature = "engine")]
pub use build::{Build, BuildSecret};
pub use environment::{Environment, read_env_file};
pub use graph::{Condition, Dependency, DependencyGraph, Selection};
pub use metadata::Metadata;
pub use model::{ComposeFile, Options, Project, extensions};
#[cfg(feature = "engine")]
pub use plan::{BuildMode, ImageAction, Plan, PlannedService, UpdateConfig, UpdateOrder};
#[cfg(all(feature = "engine", target_os = "linux"))]
pub use runtime::{Change, ChangeAction, Container, DownOptions, UpOptions, containers};
pub use serde_json::Value;

/// A diagnostic from Compose resolution, planning or execution.
#[derive(Debug)]
pub struct Error(String);

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

impl From<String> for Error {
    fn from(message: String) -> Self {
        Self(message)
    }
}

impl From<&str> for Error {
    fn from(message: &str) -> Self {
        Self(message.into())
    }
}

#[cfg(all(feature = "engine", target_os = "linux"))]
impl From<roka_oci::client::InstanceError> for Error {
    fn from(error: roka_oci::client::InstanceError) -> Self {
        Self(error.to_string())
    }
}

pub type Result<T> = std::result::Result<T, Error>;

use std::path::Path;

fn read(path: &Path) -> Result<String> {
    use std::io::Read;
    let mut text = String::new();
    std::fs::File::open(path)
        .and_then(|f| f.take(16 * 1024 * 1024 + 1).read_to_string(&mut text))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if text.len() > 16 * 1024 * 1024 {
        return Err(format!("{} exceeds 16 MiB", path.display()).into());
    }
    Ok(text)
}

pub(crate) fn flag(v: &Value, key: &str) -> Result<bool> {
    match v.get(key) {
        None | Some(Value::Bool(false)) => Ok(false),
        Some(Value::Bool(true)) => Ok(true),
        Some(Value::String(s)) if s == "true" || s == "false" => Ok(s == "true"),
        _ => Err(format!("expected boolean '{key}'").into()),
    }
}

fn scalar(value: &Value) -> Result<String> {
    match value {
        Value::String(s) => Ok(s.clone()),
        Value::Number(_) | Value::Bool(_) => Ok(value.to_string()),
        _ => Err("expected a scalar".into()),
    }
}

fn text(value: &Value) -> Result<&str> {
    value.as_str().ok_or_else(|| "expected a string".into())
}

fn array(value: &Value) -> Result<&[Value]> {
    if value.is_null() {
        return Ok(&[]);
    }
    value
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(|| "expected a list".into())
}

fn map(value: &Value) -> Result<&serde_json::Map<String, Value>> {
    value.as_object().ok_or_else(|| "expected a mapping".into())
}

fn identifier(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 128
        || name.starts_with(['-', '.'])
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        return Err("invalid Compose identifier".into());
    }
    Ok(())
}

fn keys(value: &Value, allowed: &[&str]) -> Result<()> {
    for key in map(value)?.keys() {
        if !key.starts_with("x-") && !allowed.contains(&key.as_str()) {
            return Err(format!("unsupported Compose field '{key}'").into());
        }
    }
    Ok(())
}
