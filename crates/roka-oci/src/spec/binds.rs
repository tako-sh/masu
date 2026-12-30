//! The supervisor and launcher independently enforce the service account's
//! host directory grants. Neither workload environment nor labels are policy.
use super::parse::identifier;
use serde::Deserialize;
use std::{env, path::Path, sync::OnceLock};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rule {
    source: String,
    target: String,
    #[serde(default)]
    writable: bool,
}

/// Host directory grants inherited by the supervisor and launcher at startup.
pub struct BindPolicy(Vec<Rule>);

fn absolute(path: &str) -> bool {
    path.starts_with('/')
        && !path.chars().any(|c| c == ',' || c.is_control())
        && path[1..].split('/').all(|p| !matches!(p, "" | "." | ".."))
}

impl BindPolicy {
    /// Unconfigured services permit no external host directories.
    pub fn configured() -> Result<&'static Self, String> {
        static POLICY: OnceLock<Result<BindPolicy, String>> = OnceLock::new();
        POLICY
            .get_or_init(|| match env::var("ROKA_BIND_RULES") {
                Ok(raw) => Self::parse(&raw),
                Err(env::VarError::NotPresent) => Ok(Self(vec![])),
                Err(_) => Err("Invalid ROKA_BIND_RULES".into()),
            })
            .as_ref()
            .map_err(Clone::clone)
    }

    pub(super) fn parse(raw: &str) -> Result<Self, String> {
        let rules: Vec<Rule> =
            serde_json::from_str(raw).map_err(|e| format!("Invalid ROKA_BIND_RULES: {e}"))?;
        for rule in &rules {
            if !absolute(&rule.source)
                || rule.source.starts_with("/*")
                || rule.source.split('/').any(|p| p.contains('*') && p != "*")
                || !(rule.target == "*" || absolute(&rule.target) && !rule.target.contains('*'))
            {
                return Err("Invalid source or target in ROKA_BIND_RULES".into());
            }
        }
        Ok(Self(rules))
    }

    /// A source wildcard matches one identifier. An explicit target of `*`
    /// leaves the destination to the caller's normal mount target checks.
    pub fn allows(&self, source: &Path, target: &str, read_only: bool) -> bool {
        // Internal volumes, credentials and job caches have separate checks.
        if source.starts_with(crate::data_dir()) || source.starts_with(crate::run_dir()) {
            return false;
        }
        let Some(source) = source.to_str().filter(|s| absolute(s)) else {
            return false;
        };
        absolute(target)
            && self.0.iter().any(|rule| {
                if !(read_only || rule.writable) || (rule.target != "*" && rule.target != target) {
                    return false;
                }
                let mut parts = source.split('/');
                rule.source.split('/').all(|part| match parts.next() {
                    Some(name) if part == "*" => identifier(name),
                    Some(name) => part == name,
                    None => false,
                }) && parts.next().is_none()
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_mounts_require_a_matching_service_grant() {
        let path = Path::new("/srv/projects/demo/files");
        assert!(!BindPolicy::parse("[]").unwrap().allows(path, "/src", true));
        let policy = BindPolicy::parse(
            r#"[
            {"source":"/srv/projects/*/files","target":"/src"},
            {"source":"/srv/output","target":"*","writable":true}
        ]"#,
        )
        .unwrap();
        assert!(policy.allows(path, "/src", true));
        assert!(!policy.allows(path, "/src", false));
        assert!(!policy.allows(path, "/elsewhere", true));
        assert!(policy.allows(Path::new("/srv/output"), "/work", false));
        for name in ["", ".", "..", ".hidden", "a/b", "a/../b", "*"] {
            let source = format!("/srv/projects/{name}/files");
            assert!(!policy.allows(Path::new(&source), "/src", true));
        }
        for source in [
            "/srv/projects/demo",
            "/srv/projects/demo/files/more",
            "/srv/projects/demo/file",
        ] {
            assert!(!policy.allows(Path::new(source), "/src", true));
        }
        for raw in [
            r#"[{"source":"/","target":"*"}]"#,
            r#"[{"source":"/*/files","target":"/src"}]"#,
            r#"[{"source":"/srv/**","target":"/src"}]"#,
            r#"[{"source":"/srv/../etc","target":"/src"}]"#,
            r#"[{"source":"/srv/data","target":"relative"}]"#,
            r#"[{"source":"/srv","target":"/src","write":true}]"#,
        ] {
            assert!(BindPolicy::parse(raw).is_err(), "{raw}");
        }
    }
}
