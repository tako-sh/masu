//! Persist Docker names and labels only. Roka creates bridges and volume
//! directories lazily when a task actually needs them.
use crate::{api::*, containers};
use hyper::{Request, body::Incoming};
use roka_oci::client;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Read},
    path::PathBuf,
};

type Catalog = BTreeMap<String, Value>;
#[derive(Default)]
pub struct Resources {
    file: PathBuf,
    entries: Catalog,
}

pub fn fresh_id() -> io::Result<String> {
    let mut buf = [0; 32];
    fs::File::open("/dev/urandom")?.read_exact(&mut buf)?;
    Ok(hex::encode(buf))
}

fn name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 220
        && !name.starts_with(['-', '.', '_'])
        && name
            .bytes()
            .all(|v| v.is_ascii_alphanumeric() || b"_.-".contains(&v))
}

impl Resources {
    pub fn open() -> io::Result<Self> {
        let file = roka_oci::data_dir().join("docker-resources.json");
        let entries = match fs::read(&file) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Catalog::default(),
            Err(e) => return Err(e),
        };
        Ok(Self { entries, file })
    }
    fn update(&mut self, key: String, record: Option<Value>) -> Result<()> {
        let mut next = self.entries.clone();
        if let Some(value) = record {
            next.insert(key, value);
        } else {
            next.remove(&key);
        }
        let stage = tempfile::NamedTempFile::new_in(self.file.parent().unwrap())?;
        serde_json::to_writer(&stage, &next).map_err(io::Error::other)?;
        stage.persist(&self.file).map_err(|e| e.error)?;
        self.entries = next;
        Ok(())
    }
    pub fn network(&self, key: &str) -> Result<&Value> {
        self.entries
            .get(&format!("networks/{key}"))
            .or_else(|| self.entries.values().find(|v| v["Id"] == key))
            .ok_or_else(|| missing(format!("network {key} not found")))
    }
    pub fn volume(&mut self, name: &str, labels: &Value) -> Result<Value> {
        if !name_ok(name) {
            return Err(bad("invalid volume name"));
        }
        let key = format!("volumes/{name}");
        if let Some(v) = self.entries.get(&key) {
            return Ok(v.clone());
        }
        let record = json!({"Name":name,"Labels":labels,"Driver":"local","Scope":"local"});
        self.update(key, Some(record.clone()))?;
        Ok(record)
    }
    pub async fn route(
        &mut self,
        method: &str,
        path: &str,
        q: &Query,
        req: &mut Request<Incoming>,
    ) -> Result<Reply> {
        let (kind, key) = path.split_once('/').unwrap_or((path, ""));
        let networks = kind == "networks";
        match (method, key) {
            ("GET", "") => {
                let list: Vec<_> = self
                    .entries
                    .iter()
                    .filter(|(k, v)| {
                        k.starts_with(kind)
                            && q.matches(string(v, "Id"), string(v, "Name"), "", &v["Labels"])
                    })
                    .map(|(_, v)| v)
                    .collect();
                Ok(reply(
                    200,
                    if networks {
                        json!(list)
                    } else {
                        json!({"Volumes":list,"Warnings":[]})
                    },
                ))
            }
            ("POST", "create") => {
                let cfg = body(req).await?;
                let name = string(&cfg, "Name");
                if !name_ok(name) {
                    return Err(bad("expected a resource name"));
                }
                if cfg["Options"].as_object().is_some_and(|o| !o.is_empty())
                    || cfg["DriverOpts"].as_object().is_some_and(|o| !o.is_empty())
                {
                    return Err(unsupported("network or volume driver options"));
                }
                if !networks {
                    if !matches!(string(&cfg, "Driver"), "" | "local") {
                        return Err(unsupported("this volume driver"));
                    }
                    return Ok(reply(201, self.volume(name, &cfg["Labels"])?));
                }
                if !matches!(string(&cfg, "Driver"), "" | "bridge")
                    || !array(&cfg["IPAM"]["Config"]).is_empty()
                    || cfg["EnableIPv4"] == false
                    || cfg["Ingress"] == true
                {
                    return Err(unsupported("this network configuration"));
                }
                let key = format!("networks/{name}");
                if self.entries.contains_key(&key) {
                    return Err(conflict("network already exists"));
                }
                let id = fresh_id()?;
                let record = json!({"Name":name,"Id":id,"Driver":"bridge","Scope":"local",
                    "Internal":cfg["Internal"]==true,"EnableIPv6":cfg["EnableIPv6"]==true,
                    "Labels":cfg["Labels"],"Containers":{}});
                self.update(key, Some(record))?;
                Ok(reply(201, json!({"Id":id,"Warning":""})))
            }
            ("GET" | "DELETE", key) => {
                let mut entry = if networks {
                    self.network(key)?
                } else {
                    self.entries
                        .get(path)
                        .ok_or_else(|| missing("no such volume"))?
                }
                .clone();
                let name = string(&entry, "Name").to_owned();
                if networks {
                    for task in client::list(&[]).await? {
                        if containers::endpoints(&task)[&name]["NetworkID"] == entry["Id"] {
                            entry["Containers"][string(&task, "id")] = json!({"Name":task["name"]});
                        }
                    }
                }
                if method == "GET" {
                    return Ok(reply(200, entry));
                }
                if networks {
                    if entry["Containers"]
                        .as_object()
                        .is_some_and(|v| !v.is_empty())
                    {
                        return Err(conflict("network has active endpoints"));
                    }
                } else {
                    let volume = format!("docker_{name}");
                    if client::volumes().await?.contains(&volume) {
                        client::remove_volume(&volume).await?;
                    }
                }
                self.update(format!("{kind}/{name}"), None)?;
                Ok(reply(204, Value::Null))
            }
            _ => Err(unsupported("this network or volume operation")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn compose_resource_names_survive_runtime_translation() {
        let dir = tempfile::tempdir().unwrap();
        let mut resources = Resources {
            file: dir.path().join("resources"),
            ..Default::default()
        };
        let id = fresh_id().unwrap();
        resources
            .update(
                "networks/shop_default".into(),
                Some(json!({
                    "Name":"shop_default","Id":id,"Internal":true
                })),
            )
            .unwrap();
        let cfg = json!({"Image":"alpine",
            "HostConfig":{"NetworkMode":"shop_default","Mounts":[
                {"Type":"volume","Source":"shop_data","Target":"/data"}]},
            "NetworkingConfig":{"EndpointsConfig":{"shop_default":{"Aliases":["web"]}}}
        });
        let s = crate::create::service(
            &cfg,
            &Query::parse("name=shop-web-1").unwrap(),
            &mut resources,
        )
        .unwrap();
        assert_eq!(s.networks.len(), 1);
        assert!(s.networks[0].internal);
        assert_eq!(s.networks[0].aliases, ["web", "shop-web-1"]);
        let task = json!({"labels":s.labels.iter().cloned().collect::<BTreeMap<_,_>>()});
        assert_eq!(
            containers::endpoints(&task)["shop_default"]["NetworkID"],
            id
        );
        let persisted: Catalog =
            serde_json::from_slice(&fs::read(resources.file).unwrap()).unwrap();
        assert_eq!(persisted["volumes/shop_data"]["Name"], "shop_data");
        #[cfg(target_os = "linux")]
        roka_oci::spec::Spec::try_from(s).unwrap();
    }
}
