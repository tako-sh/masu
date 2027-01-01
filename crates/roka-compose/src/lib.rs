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
//! let plan = project.plan()?;
//! assert_eq!(plan.services[0].name, "api");
//! # Ok::<(), String>(())
//! ```
mod environment;
mod model;
mod plan;
#[cfg(target_os = "linux")]
mod runtime;
mod service;

pub use environment::{Environment, read_env_file};
pub use model::{ComposeFile, Options, Project, extensions};
pub use plan::{Build, Condition, Plan, PlannedService};
#[cfg(target_os = "linux")]
pub use runtime::{BuildMode, Container, UpOptions, containers};
pub use serde_json::Value;

pub type Result<T> = std::result::Result<T, String>;

use std::path::Path;

fn read(path: &Path) -> Result<String> {
    use std::io::Read;
    let mut text = String::new();
    std::fs::File::open(path)
        .and_then(|f| f.take(16 * 1024 * 1024 + 1).read_to_string(&mut text))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if text.len() > 16 * 1024 * 1024 {
        return Err(format!("{} exceeds 16 MiB", path.display()));
    }
    Ok(text)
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
            return Err(format!("unsupported Compose field '{key}'"));
        }
    }
    Ok(())
}
