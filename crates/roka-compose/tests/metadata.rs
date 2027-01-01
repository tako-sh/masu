use roka_compose::{ComposeFile, Metadata, Options, Result, Value};
use serde::Deserialize;
use serde_json::json;
use std::collections::BTreeMap;

#[derive(Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Router<'a> {
    #[serde(borrow)]
    hosts: Vec<&'a str>,
}

#[test]
fn typed_extensions_work_without_resolution_and_preserve_nulls() -> Result<()> {
    let source = r#"
x-common: &common
  x-router: {hosts: ['${HOST:?}', other.test]}
services:
  web:
    <<: *common
    env_file: does-not-exist
    future_option: true
  worker: {x-router: null}
  store: {image: redis}
volumes: {data: {x-backup: {days: 7}}}
"#;
    let file = ComposeFile::parse(source)?;
    let meta = file.metadata();
    let entries = meta.service_extensions::<Option<Router>>("x-router")?;
    assert_eq!(entries.len(), 2);
    assert_eq!(
        entries["web"].as_ref().unwrap().hosts,
        ["${HOST:?}", "other.test"]
    );
    assert_eq!(entries["worker"], None);
    assert_eq!(meta.at::<u8>("/volumes/data/x-backup/days")?, Some(7));
    assert_eq!(
        meta.at::<Option<Router>>("/services/worker/x-router")?,
        Some(None)
    );
    assert_eq!(meta.at::<Option<Router>>("/services/store/x-router")?, None);
    assert_eq!(file.source(), source);
    assert_eq!(file.value()["services"]["web"]["future_option"], true);
    assert!(Options::new("/app").resolve(&[file]).is_err());
    Ok(())
}

#[test]
fn callers_can_deserialize_a_document_or_one_service_and_keep_other_fields() -> Result<()> {
    #[derive(Deserialize)]
    struct Stack {
        services: BTreeMap<String, Service>,
        #[serde(flatten)]
        other: BTreeMap<String, Value>,
    }

    #[derive(Deserialize)]
    struct Service {
        image: String,
        #[serde(rename = "x-schedule")]
        schedule: Option<String>,
    }

    let file = ComposeFile::parse(
        "name: shop\nx-team: {name: ops}\nservices: {worker: {image: jobs, x-schedule: hourly}}",
    )?;
    let stack: Stack = file.metadata().deserialize()?;
    assert_eq!(stack.services["worker"].image, "jobs");
    assert_eq!(stack.other["x-team"]["name"], "ops");
    let model = file.into_value();
    let meta = Metadata::new(&model);
    let worker: Service = meta.service("worker")?.unwrap();
    assert_eq!(worker.schedule.as_deref(), Some("hourly"));
    assert!(meta.service::<Service>("absent")?.is_none());
    Ok(())
}

#[test]
fn resolved_metadata_reflects_overlays_profiles_interpolation_and_edits() -> Result<()> {
    let base = ComposeFile::parse(
        "services: {web: {x-router: {hosts: [old]}}, debug: {profiles: [dev], x-router: {hosts: [dev]}}}",
    )?;
    let overlay =
        ComposeFile::parse("services: {web: {x-router: {hosts: !override ['${HOST}']}}}")?;
    let mut options = Options::new("/shop");
    options
        .environment
        .insert("HOST".into(), "shop.test".into());
    let mut project = options.resolve(&[base, overlay])?;
    let routes = project
        .metadata()
        .service_extensions::<Router>("x-router")?;
    assert_eq!(routes.len(), 1);
    assert_eq!(routes["web"].hosts, ["shop.test"]);
    project.model["services"]["web"]["x-router"]["hosts"][0] = json!("preview.test");
    assert_eq!(
        project
            .metadata()
            .at::<&str>("/services/web/x-router/hosts/0")?,
        Some("preview.test")
    );
    Ok(())
}

#[test]
fn bad_metadata_names_the_field_without_printing_its_value() {
    let model = json!({"services": {
        "api": {"x-router": {"hosts": ["primary", {"private": "secret"}]}},
        "web": {"x-router": {"hosts": ["web"]}},
    }});
    let meta = Metadata::new(&model);
    let error = meta.service_extensions::<Router>("x-router").unwrap_err();
    assert_eq!(
        error.to_string(),
        "invalid Compose metadata at services.api.x-router.hosts[1]"
    );
    assert!(meta.service_extensions::<Value>("image").is_err());
    assert!(meta.at::<Value>("services").is_err());
    for malformed in [
        json!({}),
        json!({"services":[]}),
        json!({"services":{"web":2}}),
    ] {
        assert!(
            Metadata::new(&malformed)
                .service_extensions::<Value>("x-router")
                .is_err()
        );
    }
}
