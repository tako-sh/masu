use roka_compose::{ComposeFile, Condition, DependencyGraph, Options, Result, Selection};
use serde_json::json;

#[test]
fn merged_conditions_and_optional_targets_survive_selection() -> Result<()> {
    let base = ComposeFile::parse(
        r#"
services:
  api:
    depends_on:
      migrate: {condition: service_completed_successfully}
      cache: {required: false}
      debug: {required: false}
  migrate: {depends_on: [db]}
  db: {environment: {PASSWORD: secret-value}}
  cache: {}
  debug: {profiles: [debug]}
  worker: {}
"#,
    )?;
    let overlay = ComposeFile::parse(
        r#"
services:
  api:
    depends_on:
      migrate: {required: true}
      cache: {condition: service_healthy, restart: true}
"#,
    )?;
    let project = Options::new("/test").resolve(&[base, overlay])?;
    let graph = project.dependency_graph()?;
    assert_eq!(graph.order(), ["cache", "db", "migrate", "api", "worker"]);
    let api = graph.dependencies("api").unwrap();
    assert_eq!(api["migrate"].condition, Condition::Completed);
    assert_eq!(api["cache"].condition, Condition::Healthy);
    assert!(api["cache"].restart);
    assert!(!api["cache"].required);
    assert!(!api["debug"].required);
    assert!(graph.dependencies("debug").is_none());
    assert!(graph.dependencies("worker").unwrap().is_empty());
    let selected = ["api", "api", "cache"];
    assert_eq!(
        graph.select(&selected, Selection::WithDependencies)?,
        ["cache", "db", "migrate", "api"]
    );
    let local = graph.select(&selected, Selection::Exact)?;
    assert_eq!(local, ["cache", "api"]);
    assert_eq!(
        graph.external_dependencies(local).collect::<Vec<_>>(),
        [("api", "migrate", &api["migrate"])]
    );
    assert!(
        graph
            .select(&[] as &[&str], Selection::WithDependencies)?
            .is_empty()
    );
    assert!(graph.select(&["debug"], Selection::Exact).is_err());
    assert!(
        !serde_json::to_string(&graph)
            .unwrap()
            .contains("secret-value")
    );
    Ok(())
}

#[test]
fn graph_handles_short_form_and_checks_remote_edges_before_selection() -> Result<()> {
    let mut model = json!({"services":{"web":{"depends_on":["db"]},"db":{},"other":{}}});
    let graph = DependencyGraph::from_model(&model)?;
    let db = graph.dependencies("web").unwrap()["db"];
    let mut wire = serde_json::to_value(&graph).unwrap();
    wire.as_object_mut().unwrap().remove("db");
    assert!(serde_json::from_value::<DependencyGraph>(wire).is_err());
    assert!(db.required);
    assert_eq!(db.condition, Condition::Started);
    for (value, expected) in [
        (json!(["web"]), "cycle"),
        (json!(["missing"]), "undefined dependency"),
        (json!({"other":{"condition":"invalid"}}), "condition"),
        (json!({"other":{"required":42}}), "required"),
    ] {
        model["services"]["db"]["depends_on"] = value;
        let error = DependencyGraph::from_model(&model).unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
    }
    Ok(())
}
