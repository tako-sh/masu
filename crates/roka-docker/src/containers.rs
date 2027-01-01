use crate::{api::*, streams};
use hyper::{Request, body::Incoming};
use roka_oci::client;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};

const PREFIX: &str = "sh.roka.docker.";
const IMAGE: &str = "sh.roka.docker.image";
const AUTO_REMOVE: &str = "sh.roka.docker.rm";

pub async fn list() -> Result<Vec<Value>> {
    Ok(client::list(&[])
        .await?
        .into_iter()
        .filter(|t| t["labels"][IMAGE].is_string())
        .collect())
}
pub fn endpoints(task: &Value) -> Value {
    serde_json::from_str(string(&task["labels"], "sh.roka.docker.networks"))
        .unwrap_or_else(|_| json!({}))
}
fn labels(task: &Value) -> Value {
    let mut labels = task["labels"].clone();
    if let Some(labels) = labels.as_object_mut() {
        labels.retain(|k, _| !k.starts_with(PREFIX) && k != "sh.roka.managed");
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
        let binding = json!({"HostIp":"127.0.0.1","HostPort":host.to_string()});
        if let Some(v) = ports[&key].as_array_mut() {
            v.push(binding)
        } else {
            ports[&key] = json!([binding]);
        }
        summary
            .push(json!({"IP":"127.0.0.1","PrivatePort":target,"PublicPort":host,"Type":protocol}));
    }
    (ports, json!(summary))
}
fn mounts(task: &Value) -> Vec<Value> {
    array(&task["mounts"]).iter().map(|m|{
        let name=if m["kind"]=="volume"{string(m,"source").strip_prefix("docker_").unwrap_or_default()}else{""};
        json!({"Type":m["kind"],"Name":name,"Source":m["source"],"Destination":m["target"],"RW":m["read_only"]!=true})
    }).collect()
}

pub async fn summary(q: &Query) -> Result<Reply> {
    let mut rows = Vec::new();
    for task in list().await? {
        let name = string(&task, "name");
        let state = string(&task, "state");
        let id = string(&task, "id");
        if (!q.flag("all") && state != "running") || !q.matches(id, name, state, &task["labels"]) {
            continue;
        }
        let (_, published) = port_bindings(&task);
        rows.push(json!({"Id":id,"Names":[format!("/{name}")],"Image":task["labels"][IMAGE],"ImageID":task["image"],
            "State":state,"Status":state,"Created":task["started_at"].as_i64().unwrap_or(0),"Labels":labels(&task),
            "HostConfig":{"NetworkMode":endpoints(&task).as_object().and_then(|v|v.keys().next()).map_or("default",String::as_str)},
            "Ports": published, "NetworkSettings":{"Networks":endpoints(&task)},"Mounts":mounts(&task)}));
    }
    Ok(reply(200, json!(rows)))
}
fn inspect(task: &Value) -> Value {
    let (ports, _) = port_bindings(task);
    let networks = endpoints(task);
    let mode = networks
        .as_object()
        .and_then(|v| v.keys().next())
        .map_or("default", String::as_str);
    let mut config = json!({"Image":task["labels"][IMAGE],"Labels":labels(task),"Tty":false});
    let mut state = json!({"Status":task["state"],"Pid":task["pid"],"Running":task["running"],
        "Restarting":task["state"]=="restarting","ExitCode":task["exit_code"]});
    if !string(task, "health").is_empty() {
        state["Health"] = json!({"Status":task["health"]});
        config["Healthcheck"] = json!({});
    }
    json!({"Id":task["id"],"Name":format!("/{}",string(task,"name")),"Image":task["image"],
        "State":state,"RestartCount":task["restart_count"],"Mounts":mounts(task),"Config":config,
        "HostConfig":{"NetworkMode":mode,"AutoRemove":task["labels"][AUTO_REMOVE]=="true","PortBindings":ports},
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
    if !task["labels"][IMAGE].is_string() {
        return Err(missing(format!("no such container: {name}")));
    }
    let auto_remove = task["labels"][AUTO_REMOVE] == "true";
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
