use crate::api::*;
use roka_builder::ImageRef;
use roka_oci::client;
use serde_json::json;

pub fn source(name: &str) -> Result<String> {
    let id = name.strip_prefix("sha256:").unwrap_or(name);
    if id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(format!("sha256:{id}"));
    }
    let reference = ImageRef::parse(name).map_err(|_| bad("invalid image name"))?;
    Ok(client::local_tag(&reference.canonical_name()))
}

pub async fn route(method: &str, path: &str, q: &Query) -> Result<Reply> {
    match (method, path) {
        ("GET", "json") => {
            let images=client::images().await?.into_iter()
              .filter(|image|q.matches(&image.id,&image.tags.join(" "),"",&json!({})))
              .map(|i|json!({"Id":i.id,"RepoTags":i.tags,"Size":i.allocated_bytes,"Containers":-1,"SharedSize":-1})).collect::<Vec<_>>();
            Ok(reply(200, json!(images)))
        }
        ("POST", "create") => {
            let name = q.get("fromImage");
            let tag = q.get("tag");
            let key = if tag.is_empty() {
                name.to_owned()
            } else if tag.starts_with("sha256:") {
                format!("{name}@{tag}")
            } else {
                format!("{name}:{tag}")
            };
            let reference = ImageRef::parse(&key)
                .map_err(|_| bad("invalid image name"))?
                .canonical_name();
            let platform = q.get("platform");
            let id = client::pull(&reference, (!platform.is_empty()).then_some(platform)).await?;
            client::image_tag(&id, &client::local_tag(&reference)).await?;
            Ok(reply(
                200,
                json!({"status":format!("Downloaded {reference}"),"id":id}),
            ))
        }
        ("GET", rest) if rest.ends_with("/json") => {
            let name = &rest[..rest.len() - 5];
            let mut image = client::inspect_image(&source(name)?).await?;
            image["Id"] = json!(format!(
                "sha256:{}",
                string(&image, "Id").trim_start_matches("sha256:")
            ));
            image["RepoTags"] = json!([name]);
            Ok(reply(200, image))
        }
        ("POST", rest) if rest.ends_with("/tag") => {
            let tag = q.get("tag");
            let name = q.get("repo");
            let target = if tag.is_empty() {
                name.to_owned()
            } else {
                format!("{name}:{tag}")
            };
            client::image_tag(&source(&rest[..rest.len() - 4])?, &source(&target)?).await?;
            Ok(reply(201, serde_json::Value::Null))
        }
        ("DELETE", name) => {
            client::remove_image(&source(name)?).await?;
            Ok(reply(200, json!([{"Deleted":name}])))
        }
        _ => Err(unsupported("this image operation")),
    }
}
