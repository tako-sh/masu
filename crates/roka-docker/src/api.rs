use crate::{containers, create, images, resources::Resources, streams};
use http_body_util::{BodyExt, Full, Limited, StreamBody, combinators::UnsyncBoxBody};
use hyper::{
    Request, Response,
    body::{Bytes, Frame, Incoming},
    header,
};
use roka_oci::client;
use serde_json::{Value, json};
use std::{collections::HashMap, convert::Infallible, io, sync::Arc};
use tokio::{io::DuplexStream, sync::Mutex};

pub type Body = UnsyncBoxBody<Bytes, io::Error>;
pub type Reply = Response<Body>;
pub type Result<T> = std::result::Result<T, Error>;

pub struct Engine {
    pub resources: Mutex<Resources>,
    pub execs: Mutex<HashMap<String, streams::Exec>>,
}

impl Engine {
    pub fn open() -> io::Result<Self> {
        Ok(Self {
            resources: Mutex::new(Resources::open()?),
            execs: Mutex::default(),
        })
    }
}

#[derive(Debug)]
pub struct Error(u16, String);

pub fn bad(message: impl Into<String>) -> Error {
    Error(400, message.into())
}
pub fn unsupported(message: impl Into<String>) -> Error {
    Error(501, format!("Roka does not support {}", message.into()))
}
pub fn missing(message: impl Into<String>) -> Error {
    Error(404, message.into())
}
pub fn conflict(message: impl Into<String>) -> Error {
    Error(409, message.into())
}
impl From<String> for Error {
    fn from(e: String) -> Self {
        if e == "image not found" || e.starts_with("no such container:") {
            return missing(e);
        }
        if e.contains("in use") || e.contains("already") {
            return conflict(e);
        }
        Error(500, e)
    }
}
impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error(500, e.to_string())
    }
}

pub fn reply(status: u16, value: Value) -> Reply {
    let bytes = if value.is_null() {
        Vec::new()
    } else {
        serde_json::to_vec(&value).unwrap()
    };
    fixed(status, "application/json", bytes)
}

pub fn fixed(status: u16, content_type: &str, bytes: Vec<u8>) -> Reply {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .body(
            Full::new(Bytes::from(bytes))
                .map_err(|e| match e {})
                .boxed_unsync(),
        )
        .unwrap()
}

pub fn stream(mime: &str) -> (DuplexStream, Reply) {
    use futures_util::TryStreamExt;
    let (write, read) = tokio::io::duplex(65536);
    let body = StreamBody::new(tokio_util::io::ReaderStream::new(read).map_ok(Frame::data));
    (
        write,
        Response::builder()
            .header(header::CONTENT_TYPE, mime)
            .body(body.boxed_unsync())
            .unwrap(),
    )
}

pub fn string<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or_default()
}
pub fn array(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or_default()
}
pub fn strings(v: &Value) -> Result<Vec<String>> {
    if v.is_null() {
        return Ok(vec![]);
    }
    serde_json::from_value(v.clone()).map_err(|_| bad("expected a list of strings"))
}

pub struct Query {
    params: HashMap<String, String>,
    filters: Value,
}

impl Query {
    pub fn parse(raw: &str) -> Result<Self> {
        let params: HashMap<_, _> = form_urlencoded::parse(raw.as_bytes())
            .into_owned()
            .collect();
        let filters = match params.get("filters") {
            Some(encoded) => serde_json::from_str(encoded).map_err(|_| bad("invalid filters"))?,
            None => json!({}),
        };
        if !filters.is_object() {
            return Err(bad("expected filter object"));
        }
        Ok(Self { params, filters })
    }
    pub fn get(&self, key: &str) -> &str {
        self.params.get(key).map(String::as_str).unwrap_or_default()
    }
    pub fn flag(&self, key: &str) -> bool {
        matches!(self.get(key), "true" | "1" | "True")
    }
    pub fn matches(&self, id: &str, name: &str, state: &str, labels: &Value) -> bool {
        self.filters.as_object().unwrap().iter().all(|(key, vs)| {
            let values: Vec<_> = match vs {
                Value::Object(o) => o.keys().map(String::as_str).collect(),
                Value::Array(a) => a.iter().filter_map(Value::as_str).collect(),
                _ => return false,
            };
            match key.as_str() {
                "label" => values.iter().all(|s| match s.split_once('=') {
                    Some((k, v)) => labels[k] == v,
                    None => labels.get(*s).is_some(),
                }),
                "name" => values.iter().any(|s| {
                    name.contains(
                        s.trim_start_matches('^')
                            .trim_start_matches('/')
                            .trim_end_matches('$'),
                    )
                }),
                "id" => values.iter().any(|s| id.starts_with(s)),
                "status" => values.contains(&state),
                _ => false,
            }
        })
    }
}

pub async fn body(req: &mut Request<Incoming>) -> Result<Value> {
    let bytes = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        Limited::new(req.body_mut(), 1 << 20).collect(),
    )
    .await
    .map_err(|_| bad("request body timeout"))?
    .map_err(|_| bad("invalid or oversized request"))?
    .to_bytes();
    serde_json::from_slice(&bytes).map_err(|_| bad("invalid JSON request"))
}

const VERSION: &str = "1.48";
fn arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        a => a,
    }
}
fn unversioned(path: &str) -> Result<&str> {
    if let Some((version, rest)) = path.strip_prefix("v1.").and_then(|p| p.split_once('/')) {
        if !matches!(version.parse::<u32>(), Ok(24..=48)) {
            return Err(bad("supported Docker API range is 1.24 to 1.48"));
        }
        return Ok(rest);
    }
    Ok(path)
}
pub async fn handle(
    engine: Arc<Engine>,
    req: Request<Incoming>,
) -> std::result::Result<Reply, Infallible> {
    let mut res = dispatch(engine, req)
        .await
        .unwrap_or_else(|Error(status, message)| reply(status, json!({"message":message})));
    for (key, value) in [
        ("api-version", VERSION),
        ("ostype", "linux"),
        ("server", concat!("Roka/", env!("CARGO_PKG_VERSION"))),
    ] {
        res.headers_mut().insert(key, value.parse().unwrap());
    }
    Ok(res)
}
async fn dispatch(engine: Arc<Engine>, mut req: Request<Incoming>) -> Result<Reply> {
    let q = Query::parse(req.uri().query().unwrap_or(""))?;
    let path = percent_encoding::percent_decode_str(req.uri().path())
        .decode_utf8()
        .map_err(|_| bad("invalid URL"))?
        .into_owned();
    let path = unversioned(path.trim_start_matches('/'))?;
    let method = req.method().clone();
    let method = method.as_str();
    let version = env!("CARGO_PKG_VERSION");
    match (method, path) {
        ("GET" | "HEAD", "_ping") => {
            client::check_runtime().await?;
            Ok(fixed(200, "text/plain", b"OK".to_vec()))
        }
        ("GET", "version") => Ok(reply(
            200,
            json!({"Version":version,"ApiVersion":VERSION,
            "MinAPIVersion":"1.24","Os":"linux","Arch":arch(),"Platform":{"Name":"Roka"}}),
        )),
        ("GET", "info") => {
            let tasks = client::list(&[]).await?;
            let running = tasks.iter().filter(|t| t["running"] == true).count();
            Ok(reply(
                200,
                json!({"ID":"roka","Name":"roka","ServerVersion":version,"OSType":"linux",
                "OperatingSystem":"Roka","Architecture":arch(),"Driver":"overlay",
                "NCPU":std::thread::available_parallelism().map_or(1,usize::from),"SecurityOptions":["name=rootless"],
                "Containers":tasks.len(),"ContainersRunning":running,"ContainersStopped":tasks.len()-running,
                "Images":client::images().await?.len(),
                "Swarm":{"LocalNodeState":"inactive"},"Plugins":{"Network":["bridge"],"Volume":["local"]}}),
            ))
        }
        ("GET", "containers/json") => containers::summary(&q).await,
        ("POST", "containers/create") => {
            let config = body(&mut req).await?;
            let mut resources = engine.resources.lock().await;
            let service = create::service(&config, &q, &mut resources)?;
            let id = client::create(service).await?;
            Ok(reply(201, json!({"Id":id,"Warnings":[]})))
        }
        (_, route) if route.starts_with("images/") => images::route(method, &route[7..], &q).await,
        _ => match path.split('/').collect::<Vec<_>>().as_slice() {
            ["containers", name] => {
                containers::route(&engine, method, name, "", &q, &mut req).await
            }
            ["containers", name, action] => {
                containers::route(&engine, method, name, action, &q, &mut req).await
            }
            ["networks" | "volumes", ..] => {
                engine
                    .resources
                    .lock()
                    .await
                    .route(method, path, &q, &mut req)
                    .await
            }
            ["exec", id, action] => streams::exec(engine, id, method, action, &mut req).await,
            _ => Err(unsupported(format!("{method} {path}"))),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn version_and_filters() {
        assert_eq!(
            unversioned("v1.48/containers/json").unwrap(),
            "containers/json"
        );
        assert!(unversioned("v1.49/containers/json").is_err());
        for f in [
            r#"{"label":["a=1","b"]}"#,
            r#"{"label":{"a=1":true,"b":true}}"#,
        ] {
            let q = Query::parse(&format!("filters={f}")).unwrap();
            assert!(q.matches("", "", "", &json!({"a":"1","b":"2"})));
            assert!(!q.matches("", "", "", &json!({"a":"1"})));
        }
    }
}
