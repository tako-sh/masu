//! Resolve files and submit individual build contexts on the Mac. Never ask
//! the guest to resolve a host path or to interpret the caller's environment.
use super::{Action, Compose, Result};
use crate::{Command, cli::BuildArgs, machine::host};
use roka_compose::{Build, ImageAction, PlannedService};
use std::process::ExitCode;

// Consume every host path here. A guest can pull a registry image itself,
// but a local context must go through the host's cached build transport.
fn host_build(service: &mut PlannedService, action: &Action) -> Option<Build> {
    let source = service.image_action(action.build_mode());
    let build = service.build.take()?;
    let submit = match action {
        Action::Build { .. } => true,
        Action::Up { .. } => match source {
            ImageAction::Skip | ImageAction::Pull => return None,
            ImageAction::Build | ImageAction::LocalOrBuild => true,
            ImageAction::LocalOnly | ImageAction::LocalOrPull => false,
        },
        _ => false,
    };
    // Use the local tag after a build or with --no-build. Also keep buildable
    // services out of the registry-only compose pull command.
    service.pull_policy = "never".into();
    submit.then_some(build)
}

pub(crate) async fn run(mut args: Box<Compose>) -> Result<ExitCode> {
    let attach = args.foreground();
    let plan = args.plan.as_mut().ok_or("missing Compose plan")?;
    let build_only = matches!(args.action, Action::Build { .. });
    let up = matches!(args.action, Action::Up { .. });
    if up
        && plan.services.iter().any(|s| {
            s.replicas > 0
                && s.request
                    .mounts
                    .iter()
                    .any(|v| matches!(v, roka_oci::service::Mount::Bind { .. }))
        })
    {
        return Err("host bind mounts require Linux. Use a named volume on macOS".into());
    }
    for service in &mut plan.services {
        if let Some(spec) = host_build(service, &args.action) {
            let status = host::run(Command::Build(BuildArgs {
                context: spec.context,
                file: spec.dockerfile,
                platform: service.platform.clone(),
                target: spec.target,
                build_arg: spec.args.into_iter().map(|(k, v)| (k, Some(v))).collect(),
                build_context: vec![],
                secret: vec![],
                secret_values: Default::default(),
                no_cache: spec.no_cache,
                pull: spec.pull,
                network: spec.network,
                tag: Some(service.request.image.clone()),
                load: true,
                compression: Default::default(),
                oci: None,
                docker_tar: None,
                bundle: None,
                store: None,
                capture_output: false,
                run_timeout_secs: None,
                push: None,
                remote_only: false,
            }))
            .await?;
            if status != ExitCode::SUCCESS {
                return Ok(status);
            }
        }
    }
    if build_only {
        return Ok(ExitCode::SUCCESS);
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
    fn guest_keeps_explicit_pulls_and_never_receives_a_host_context() {
        #[derive(Parser)]
        struct Cli {
            #[command(subcommand)]
            action: Action,
        }
        for (args, scale, policy, submit, guest_policy) in [
            (vec!["up"], 1, "always", false, "always"),
            (vec!["up", "--no-build"], 1, "always", false, "always"),
            (vec!["up", "--build"], 1, "always", true, "never"),
            (vec!["up"], 0, "missing", false, "missing"),
            (vec!["up", "--build"], 0, "build", false, "build"),
            (vec!["up"], 1, "missing", true, "never"),
            (vec!["up", "--no-build"], 1, "missing", false, "never"),
            (vec!["build"], 0, "always", true, "never"),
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
            let service = &mut plan.services[0];
            assert_eq!(host_build(service, &cli.action).is_some(), submit);
            assert_eq!(service.pull_policy, guest_policy);
            assert!(service.build.is_none());
        }
    }
}
