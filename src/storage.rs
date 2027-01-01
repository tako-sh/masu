use crate::{Result, cli::ImageCommand, image};
use roka_builder::Store;
use roka_oci::client;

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
    let cache = tokio::task::spawn_blocking(move || prune_builder(apply))
        .await?
        .map_err(|e| format!("{report}Builder cache operation failed. {e}"))?;
    report.push_str(&cache);
    Ok(report)
}

fn prune_builder(apply: bool) -> roka_builder::Result<String> {
    let store = Store::from_env()?;
    if !apply {
        let bytes = store.cache_usage()?.reclaimable_bytes;
        return Ok(format!(
            "Dry run. Estimated reclaimable space in the builder cache is {bytes} bytes.\n"
        ));
    }
    let result = store.prune_cache_report()?;
    let mut report = format!(
        "Removed {} allocated bytes from the builder cache.\n",
        result.removed_bytes
    );
    if result.pending_bytes > 0 {
        report.push_str(&format!(
            "{} builder cache bytes are still pending deletion.\n",
            result.pending_bytes
        ));
    }
    if result.pending_unreadable {
        report
            .push_str("Some builder cache directories awaiting deletion could not be measured.\n");
    }
    Ok(report)
}
