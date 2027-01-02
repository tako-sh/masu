//! Resolve files and submit individual build contexts on the Mac. Never ask
//! the guest to resolve a host path or to interpret the caller's environment.
use super::{Action, Compose, Result};
use crate::{Command, machine::host};
use roka_compose::{BuildSecret, ImageAction, Plan};
use std::process::ExitCode;

// Keep only the build and bind inputs needed for this invocation. A scaled
// down or registry-only service may still supply a service: image to a build.
fn select_inputs(plan: &mut Plan, action: &Action) -> Result<()> {
    let up = action.reconcile().is_some();
    if up
        && plan
            .services
            .iter()
            .any(|s| s.replicas > 0 && !s.request.udp_ports.is_empty())
    {
        return Err("UDP publishing requires Linux".into());
    }
    let targets: Vec<_> = plan
        .services
        .iter()
        .filter(|s| {
            s.build.is_some()
                && (matches!(action, Action::Build { .. })
                    || up
                        && matches!(
                            s.image_action(action.build_mode()),
                            ImageAction::Build | ImageAction::LocalOrBuild
                        ))
        })
        .map(|s| s.name.as_str())
        .collect();
    let needed: std::collections::BTreeSet<_> = plan
        .build_order(targets)?
        .into_iter()
        .map(str::to_owned)
        .collect();
    plan.build_inputs.retain(|name, _| needed.contains(name));
    for service in &mut plan.services {
        if !up || service.replicas == 0 {
            service
                .request
                .mounts
                .retain(|m| !matches!(m, roka_oci::service::Mount::Bind { .. }));
        }
        if service.build.is_none() {
            continue;
        }
        let source = service.image_action(action.build_mode());
        if matches!(action, Action::Build { .. })
            || up && matches!(source, ImageAction::Build | ImageAction::LocalOrBuild)
        {
            service.pull_policy = "build".into();
        } else {
            // Avoid pulling a generated local tag for --no-build or compose pull.
            if !up || !matches!(source, ImageAction::Skip | ImageAction::Pull) {
                service.pull_policy = "never".into();
            }
            let build = service.build.take().unwrap();
            if needed.contains(&service.name) {
                plan.build_inputs.insert(service.name.clone(), build);
            }
        }
    }
    Ok(())
}

pub(crate) async fn run(mut args: Box<Compose>) -> Result<ExitCode> {
    let attach = args.foreground();
    let preview = args.preview();
    let plan = args.plan.as_mut().ok_or("missing Compose plan")?;
    select_inputs(plan, &args.action)?;
    if preview {
        return host::run(Command::Compose(args)).await;
    }
    for build in plan
        .services
        .iter_mut()
        .filter_map(|s| s.build.as_mut())
        .chain(plan.build_inputs.values_mut())
    {
        build.context = build.context.canonicalize()?;
        if let Some(file) = &mut build.dockerfile {
            *file = build
                .context
                .join(&*file)
                .canonicalize()?
                .strip_prefix(&build.context)
                .map_err(|_| "Dockerfile must be inside the build context")?
                .to_owned();
        }
        for secret in build.secrets.values_mut() {
            *secret = BuildSecret::Bytes(secret.read()?);
        }
    }
    if !attach {
        return host::run(Command::Compose(args)).await;
    }
    // Settle the guest's port leases before blocking on attached output.
    if let Action::Up { detach, .. } = &mut args.action {
        *detach = true;
    }
    let mut follow = args.clone();
    follow.action = Action::Attach;
    if let Some(plan) = &mut follow.plan {
        plan.build_inputs.clear();
        for service in &mut plan.services {
            service.build = None;
            service.request.mounts.clear();
        }
    }
    let status = host::run(Command::Compose(args)).await?;
    if status != ExitCode::SUCCESS {
        return Ok(status);
    }
    host::run(Command::Compose(follow)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use roka_compose::{ComposeFile, Options};

    #[test]
    fn guest_receives_only_the_builds_chosen_by_image_policy() {
        #[derive(Parser)]
        struct Cli {
            #[command(subcommand)]
            action: Action,
        }
        for (args, scale, policy, submit, guest_policy) in [
            (vec!["up"], 1, "always", false, "always"),
            (vec!["up", "--no-build"], 1, "always", false, "always"),
            (vec!["up", "--build"], 1, "always", true, "build"),
            (vec!["up"], 0, "missing", false, "missing"),
            (vec!["up", "--build"], 0, "build", false, "build"),
            (vec!["up"], 1, "missing", true, "build"),
            (vec!["up", "--no-build"], 1, "missing", false, "never"),
            (vec!["build"], 0, "always", true, "build"),
            (vec!["pull"], 1, "always", false, "never"),
        ] {
            let cli = Cli::parse_from(std::iter::once("compose").chain(args));
            let file = ComposeFile::parse(format!(
                "services: {{web: {{image: demo, build: ., scale: {scale}, pull_policy: {policy}}}}}"
            )).unwrap();
            let mut plan = Options::new("/example")
                .resolve(&[file])
                .unwrap()
                .plan()
                .unwrap();
            select_inputs(&mut plan, &cli.action).unwrap();
            let service = &plan.services[0];
            assert_eq!(service.build.is_some(), submit);
            assert_eq!(service.pull_policy, guest_policy);
        }
    }
}
