//! Resolve files and submit individual build contexts on the Mac. Never ask
//! the guest to resolve a host path or to interpret the caller's environment.
use super::{Action, Compose, Result};
use crate::{Command, cli::BuildArgs, machine::host};
use std::process::ExitCode;

pub(crate) async fn run(mut args: Box<Compose>) -> Result<ExitCode> {
    let attach = args.foreground();
    let plan = args.plan.as_mut().ok_or("missing Compose plan")?;
    let build_only = matches!(args.action, Action::Build { .. });
    let build = matches!(
        args.action,
        Action::Up {
            no_build: false,
            ..
        }
    ) || build_only;
    if matches!(args.action, Action::Up { .. })
        && plan.services.iter().any(|s| {
            s.request
                .mounts
                .iter()
                .any(|v| matches!(v, roka_oci::service::Mount::Bind { .. }))
        })
    {
        return Err("host bind mounts require Linux. Use a named volume on macOS".into());
    }
    for service in &mut plan.services {
        let Some(spec) = service.build.take() else {
            continue;
        };
        if build {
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
        // The build command has installed the image in the guest's tag store.
        // Don't pull an identically named registry image if the tag goes away.
        service.pull_policy = "never".into();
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
