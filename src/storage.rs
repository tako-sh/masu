use crate::{Result, cli::ImageCommand, image};
use roka_builder::Store;
use roka_oci::client;
use std::fmt::Write;

pub(crate) async fn df(json: bool) -> Result<String> {
    let images = client::images().await?;
    let count = images.len();
    let allocated = images
        .into_iter()
        .map(|i| i.allocated_bytes)
        .fold(0, u64::saturating_add);
    let reclaimable = client::prune_images(&[], false)
        .await?
        .into_iter()
        .map(|i| i.allocated_bytes)
        .fold(0, u64::saturating_add);
    let volumes = client::volumes().await?.len();
    let containers = client::ps(true).await?.len();
    let builder = tokio::task::spawn_blocking(|| Store::from_env()?.cache_usage()).await??;
    if json {
        let value = serde_json::json!({
            "images": {
                "count": count,
                "allocated_bytes": allocated,
                "reclaimable_bytes": reclaimable,
            },
            "builder": {
                "allocated_bytes": builder.allocated_bytes,
                "reclaimable_bytes": builder.reclaimable_bytes,
            },
            "volumes": volumes,
            "containers": containers,
        });
        return Ok(format!("{value}\n"));
    }
    Ok(format!(
        "RESOURCE      COUNT  ALLOCATED BYTES  RECLAIMABLE BYTES\n\
         Images        {count:>5}  {allocated:>15}  {reclaimable:>17}\n\
         Builder cache     -  {:>15}  {:>17}\n\
         Volumes       {volumes:>5}\n\
         Containers    {containers:>5}\n",
        builder.allocated_bytes, builder.reclaimable_bytes,
    ))
}

pub(crate) async fn prune(apply: bool, keep: Vec<String>, builder: bool) -> Result<String> {
    let mut report = image::manage(ImageCommand::Prune { apply, keep }).await?;
    if !builder {
        return Ok(report);
    }
    let bytes = tokio::task::spawn_blocking(move || {
        let store = Store::from_env()?;
        if apply {
            store.prune_cache()
        } else {
            store.cache_usage().map(|usage| usage.reclaimable_bytes)
        }
    })
    .await?
    .map_err(|e| format!("{report}Builder cache operation failed. {e}"))?;
    let action = if apply {
        "Removed"
    } else {
        "Dry run. Would remove"
    };
    writeln!(
        report,
        "{action} {bytes} allocated bytes from the builder cache."
    )?;
    Ok(report)
}
