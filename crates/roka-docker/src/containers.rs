use crate::{api::*, streams};
use hyper::{Request, body::Incoming};
use roka_oci::client;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};

const IMAGE: &str = "sh.roka.docker.image";
const AUTO_REMOVE: &str = "sh.roka.docker.rm";

// The Docker adapter and native CLI preserve the caller's image name under
// different labels. An embedded client can also launch directly by digest.
fn image(task: &Value) -> &str {
    [IMAGE, "sh.roka.image"]
        .into_iter()
        .filter_map(|key| task["labels"][key].as_str())
        .find(|name| !name.is_empty())
        .unwrap_or_else(|| string(task, "image"))
}

fn auto_remove(task: &Value) -> bool {
    task["auto_remove"] == true || task["labels"][AUTO_REMOVE] == "true"
}

pub fn endpoints(task: &Value) -> Value {
    if let Some(settings) = task["labels"]["sh.roka.docker.networks"].as_str() {
        return serde_json::from_str(settings).unwrap_or_else(|_| json!({}));
    }
    let mut result = json!({});
    if let Some(networks) = task["networks"].as_object() {
        for (name, aliases) in networks {
            result[name] = json!({"Aliases":aliases});
        }
    }
    result
}

fn network_mode(networks: &Value) -> &str {
    networks
        .as_object()
        .and_then(|v| v.keys().next())
        .map_or("default", String::as_str)
}

fn labels(task: &Value) -> Value {
    let mut labels = task["labels"].clone();
    if let Some(labels) = labels.as_object_mut() {
        labels.retain(|k, _| !k.starts_with("sh.roka."));
    }
    labels
}

fn port_bindings(task: &Value) -> (Value, Value) {
    let mut ports = json!({});
    let mut summary = vec![];
    for p in array(&task["ports"]) {
        let protocol = p["protocol"].as_str().unwrap_or("tcp");
        let target = p["target"].as_u64().unwrap_or_default();
        let host = p["host"].as_u64().unwrap_or_default();
        let key = format!("{target}/{protocol}");
        let ip = p["peer_address"].as_str().unwrap_or("127.0.0.1");
        let binding = json!({"HostIp":ip,"HostPort":host.to_string()});
        if let Some(v) = ports[&key].as_array_mut() {
            v.push(binding)
        } else {
            ports[&key] = json!([binding]);
        }
        summary.push(json!({"IP":ip,"PrivatePort":target,"PublicPort":host,"Type":protocol}));
    }
    (ports, json!(summary))
}

fn mounts(task: &Value) -> Vec<Value> {
    let docker = task["labels"][IMAGE].is_string();
    array(&task["mounts"])
        .iter()
        .map(|m| {
            let source = string(m, "source");
            let name = match (string(m, "kind"), docker) {
                ("volume", true) => source.strip_prefix("docker_").unwrap_or(source),
                ("volume", false) => source,
                _ => "",
            };
            json!({
                "Type":m["kind"], "Name":name, "Source":m["source"],
                "Destination":m["target"], "RW":m["read_only"]!=true
            })
        })
        .collect()
}

pub async fn summary(q: &Query) -> Result<Reply> {
    let tasks = client::list(&[]).await?;
    let rows: Vec<_> = tasks
        .iter()
        .filter_map(|task| summary_row(task, q))
        .collect();
    Ok(reply(200, Value::Array(rows)))
}

fn summary_row(task: &Value, q: &Query) -> Option<Value> {
    let name = string(task, "name");
    let state = string(task, "state");
    let id = string(task, "id");
    if !q.flag("all") && !matches!(state, "running" | "restarting") {
        return None;
    }
    let labels = labels(task);
    if !q.matches(id, name, state, &labels) {
        return None;
    }
    let (_, published) = port_bindings(task);
    let networks = endpoints(task);
    Some(json!({
        "Id":id,"Names":[format!("/{name}")],"Image":image(task),"ImageID":task["image"],
        "State":state,"Status":state,"Created":task["started_at"].as_i64().unwrap_or(0),"Labels":labels,
        "HostConfig":{"NetworkMode":network_mode(&networks)},"Ports": published,
        "NetworkSettings":{"Networks":networks},"Mounts":mounts(task)
    }))
}

fn inspect(task: &Value) -> Value {
    let (ports, _) = port_bindings(task);
    let networks = endpoints(task);
    let mode = network_mode(&networks);
    let mut config = json!({"Image":image(task),"Labels":labels(task),"Tty":false});
    let mut state = json!({"Status":task["state"],"Pid":task["pid"],"Running":task["running"],
        "Restarting":task["state"]=="restarting","ExitCode":task["exit_code"]});
    if !string(task, "health").is_empty() {
        state["Health"] = json!({"Status":task["health"]});
        config["Healthcheck"] = json!({});
    }
    json!({"Id":task["id"],"Name":format!("/{}",string(task,"name")),"Image":task["image"],
        "State":state,"RestartCount":task["restart_count"],"Mounts":mounts(task),"Config":config,
        "HostConfig":{"NetworkMode":mode,"AutoRemove":auto_remove(task),"PortBindings":ports},
        "NetworkSettings":{"Ports":ports,"Networks":networks}})
}

pub async fn route(
    engine: &Arc<Engine>,
    method: &str,
    name: &str,
    action: &str,
    q: &Query,
    req: &mut Request<Incoming>,
) -> Result<Reply> {
    let id = client::resolve_task(name).await?;
    let task = client::inspect(&id).await?;
    if task.is_null() {
        return Err(missing(format!("no such container: {name}")));
    }
    let auto_remove = auto_remove(&task);
    let grace = if q.get("t").is_empty() {
        task["stop_timeout"].as_u64().unwrap_or(10)
    } else {
        q.get("t")
            .parse::<u64>()
            .map_err(|_| bad("invalid stop timeout"))?
    };
    if grace > 86400 {
        return Err(bad("excessive stop timeout"));
    }
    match (method, action) {
        ("GET", "json") => return Ok(reply(200, inspect(&task))),
        ("POST", "start" | "restart") => {
            if action == "restart" {
                if auto_remove {
                    return Err(conflict("cannot restart auto-remove container"));
                }
                client::stop(&id, grace).await?;
            } else if task["running"] == true {
                return Ok(reply(304, Value::Null));
            }
            client::start(&id).await?;
            if auto_remove {
                tokio::spawn(async move {
                    if client::wait(&id).await.is_ok() {
                        // Let already-attached clients drain short-lived output.
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        let _ = client::remove_stopped(&id).await;
                    }
                });
            }
        }
        ("POST", "stop") => client::stop(&id, grace).await?,
        ("POST", "kill") => match q.get("signal") {
            "" | "KILL" | "SIGKILL" | "9" => client::stop(&id, 0).await?,
            "TERM" | "SIGTERM" | "15" => client::terminate(&id).await?,
            _ => return Err(unsupported("this signal")),
        },
        ("DELETE", "") => {
            if q.flag("force") {
                client::remove(&id).await?
            } else {
                client::remove_stopped(&id).await?
            }
        }
        ("POST", "wait") => return streams::wait(id, q).await,
        ("POST", "attach") | ("GET", "logs") => {
            return streams::output(req, id, q, action == "attach").await;
        }
        ("POST", "exec") => return streams::new_exec(engine, id, req).await,
        _ => return Err(unsupported(format!("{method} containers/{action}"))),
    }
    Ok(reply(204, Value::Null))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_compose_metadata_matches_in_list_and_inspect() {
        let task = json!({
            "id":"abcd", "name":"shop-web-1", "state":"running", "running":true,
            "image":"sha256:1234", "health":"healthy", "auto_remove":true,
            "labels":{"sh.roka.image":"app:dev","sh.roka.managed":"true",
                      "com.docker.compose.service":"web","app":"store"},
            "networks":{"shop_default":["web","store"]},
            "ports":[{"host":8053,"target":53,"protocol":"udp","peer_address":"fd00::ab"}],
            "mounts":[{"kind":"volume","source":"docker_data","target":"/data"}]
        });
        let query =
            Query::parse(r#"filters={"label":["com.docker.compose.service=web"]}"#).unwrap();
        let row = summary_row(&task, &query).unwrap();
        let details = inspect(&task);
        assert_eq!(row["Image"], "app:dev");
        assert_eq!(details["Config"]["Image"], row["Image"]);
        assert_eq!(row["ImageID"], details["Image"]);
        assert_eq!(
            row["Labels"],
            json!({"com.docker.compose.service":"web","app":"store"})
        );
        assert_eq!(details["Config"]["Labels"], row["Labels"]);
        assert_eq!(details["HostConfig"]["AutoRemove"], true);
        assert_eq!(details["State"]["Health"]["Status"], "healthy");
        assert_eq!(row["Mounts"][0]["Name"], "docker_data");
        assert_eq!(
            row["NetworkSettings"]["Networks"]["shop_default"]["Aliases"],
            json!(["web", "store"])
        );
        assert_eq!(
            details["NetworkSettings"]["Networks"],
            row["NetworkSettings"]["Networks"]
        );
        assert_eq!(row["Ports"][0]["Type"], "udp");
        assert_eq!(
            details["NetworkSettings"]["Ports"]["53/udp"][0]["HostIp"],
            "fd00::ab"
        );
    }

    #[test]
    fn embedded_task_without_labels_uses_digest_and_respects_all() {
        let task =
            json!({"id":"abc","name":"db","state":"exited","labels":{},"image":"sha256:1234"});
        assert!(summary_row(&task, &Query::parse("").unwrap()).is_none());
        let row = summary_row(&task, &Query::parse("all=1").unwrap()).unwrap();
        assert_eq!(row["Image"], "sha256:1234");
        assert_eq!(inspect(&task)["Config"]["Image"], row["Image"]);
    }

    #[test]
    fn docker_owned_volumes_and_networks_keep_their_docker_names_and_ids() {
        let task = json!({
            "labels":{"sh.roka.docker.image":"app:test","sh.roka.docker.rm":"true",
                      "sh.roka.docker.networks":json!({"net":{"NetworkID":"abc"}}).to_string()},
            "networks":{"docker_net":["app"]},
            "mounts":[{"kind":"volume","source":"docker_data"}]
        });
        let details = inspect(&task);
        assert_eq!(details["Config"]["Image"], "app:test");
        assert_eq!(details["HostConfig"]["AutoRemove"], true);
        assert_eq!(
            details["NetworkSettings"]["Networks"],
            json!({"net":{"NetworkID":"abc"}})
        );
        assert_eq!(details["Mounts"][0]["Name"], "data");
    }
}
