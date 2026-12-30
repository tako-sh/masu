use crate::{Result, cli::ImageCommand, container::is_id};
use roka_builder::ImageRef;
use roka_oci::client;

pub(crate) fn source(name: &str) -> Result<String> {
    let raw = name.strip_prefix("sha256:").unwrap_or(name);
    if is_id(raw) {
        return Ok(format!("sha256:{raw}"));
    }
    Ok(client::local_tag(&ImageRef::parse(name)?.canonical_name()))
}

pub(crate) fn tag(name: &str) -> Result<String> {
    let parsed = ImageRef::parse(name)?;
    if parsed.digest.is_some() || is_id(name) || name.starts_with("sha256:") {
        return Err("expected a mutable image tag".into());
    }
    Ok(client::local_tag(&parsed.canonical_name()))
}

pub(crate) async fn push(name: &str, target: Option<&str>) -> Result<String> {
    let source = source(name)?;
    if target.is_none() && source.starts_with("sha256:") {
        return Err("provide a registry destination when pushing an image ID".into());
    }
    let destination = ImageRef::parse(target.unwrap_or(name))?.canonical_name();
    Ok(client::push(&source, &destination).await?)
}

pub(crate) async fn list(json: bool) -> Result<String> {
    use std::fmt::Write;
    let images = client::images().await?;
    if json {
        return Ok(format!("{}\n", serde_json::to_string(&images)?));
    }
    let mut out = String::from("IMAGE ID  ALLOCATED BYTES  TAGS\n");
    for image in images {
        writeln!(
            out,
            "{}  {}  {}",
            image.id,
            image.allocated_bytes,
            image.tags.join(", ")
        )?;
    }
    Ok(out)
}

pub(crate) async fn manage(cmd: ImageCommand) -> Result<String> {
    match cmd {
        ImageCommand::Ls { json } => list(json).await,
        ImageCommand::Inspect { image } => {
            let info = client::inspect_image(&source(&image)?).await?;
            Ok(format!("{}\n", serde_json::to_string_pretty(&info)?))
        }
        ImageCommand::Rm { image } => {
            client::remove_image(&source(&image)?).await?;
            Ok(String::new())
        }
        ImageCommand::Prune { apply, keep } => {
            use std::fmt::Write;
            let images = client::prune_images(&keep, apply).await?;
            let mut report = String::new();
            let mut total = 0u128;
            for image in &images {
                total += u128::from(image.allocated_bytes);
                writeln!(report, "{}  {} bytes", image.id, image.allocated_bytes)?;
            }
            let action = if apply {
                "Removed"
            } else {
                "Dry run. Would remove"
            };
            let count = images.len();
            let suffix = if count == 1 { "" } else { "s" };
            writeln!(
                report,
                "{action} {count} runtime image{suffix} ({total} allocated bytes)."
            )?;
            if !apply && !images.is_empty() {
                report.push_str(
                    "Use --keep IMAGE for each external deployment and --apply to delete.\n",
                );
            }
            Ok(report)
        }
    }
}
