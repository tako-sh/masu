//! A separate executable with its own main, just like an embedding application.

use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

use roka_builder::{BuildOptions, Result, build, enable_namespace_helper};

fn main() -> Result<()> {
    if !cfg!(target_os = "linux") {
        return Ok(());
    }
    if let Some(mode) = env::var_os("ROKA_TEST_HOST") {
        if mode == "enabled" {
            enable_namespace_helper();
        }
        // A helper request must never reach the host's normal entry point.
        assert!(env::args_os().nth(1).is_none());
        let mut options = BuildOptions::new("context");
        options.store = Some("store".into());
        let image = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(build(options))?;
        assert_eq!(image.config["config"]["Labels"]["origin"], "host");
        return Ok(());
    }

    let dir = tempfile::tempdir()?;
    let host = env::current_exe()?;
    assert_ne!(host.file_name().unwrap(), "roka");
    let child = |mode| {
        let mut cmd = Command::new(&host);
        cmd.current_dir(dir.path())
            .env("ROKA_TEST_HOST", mode)
            .env("PATH", dir.path());
        cmd
    };
    // Dispatch still works as root, where no namespace wrapper is needed.
    let missing_request = child("enabled").arg("__roka-builder-helper").status()?;
    assert_eq!(missing_request.code(), Some(2));
    fs::create_dir(dir.path().join("context"))?;
    let recipe = dir.path().join("context/Dockerfile");
    fs::write(dir.path().join("context/input"), b"data")?;
    fs::write(
        &recipe,
        "FROM scratch\nCOPY input /out\nLABEL origin=host\n",
    )?;
    // Stand in for util-linux when the test runner lacks user namespaces.
    // Require the host to handle the request and produce a response. Falling
    // back to an in-process build must not make the opt-in assertion pass.
    let unshare = dir.path().join("unshare");
    fs::write(
        &unshare,
        "#!/bin/sh\nshift 5\n\"$@\" && test -s \"$4\" && printf %s \"$1\" > invoked\n",
    )?;
    fs::set_permissions(unshare, fs::Permissions::from_mode(0o755))?;
    let invoked = dir.path().join("invoked");
    // Cold and cached direct copies stay in-process even after opt-in.
    for _ in 0..2 {
        assert!(child("enabled").status()?.success());
        assert!(!invoked.exists());
    }
    fs::write(&recipe, "FROM scratch\nWORKDIR /app\nLABEL origin=host\n")?;
    assert!(child("disabled").status()?.success());
    assert!(!invoked.exists());
    assert!(child("enabled").status()?.success());
    if unsafe { libc::geteuid() } != 0 {
        assert_eq!(fs::read(invoked)?, host.as_os_str().as_encoded_bytes());
    } else {
        assert!(!invoked.exists());
    }
    Ok(())
}
