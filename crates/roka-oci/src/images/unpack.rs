use super::check;
use std::{
    io::{Error, ErrorKind, Result},
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

/// Check the actual unpack helper selected by the runtime.
pub fn checked_umoci() -> Result<&'static str> {
    let umoci = if Path::new("/usr/local/libexec/roka/umoci").try_exists()? {
        "/usr/local/libexec/roka/umoci"
    } else {
        "/usr/bin/umoci"
    };
    let version = Command::new(umoci).arg("--version").env_clear().output()?;
    let line = String::from_utf8_lossy(&version.stdout);
    let package = line.lines().next().unwrap_or_default().split('+').next();
    check(
        version.status.success()
            && matches!(
                package,
                Some("umoci version 0.6.0" | "umoci version v0.6.0")
            ),
        "requires reviewed umoci 0.6.0",
    )?;
    Ok(umoci)
}

// umoci gets a synthetic, verified, local-only layout. Its only writable
// host mount is the throwaway output directory. No ambient environment,
// runtime sockets, application mounts, registry credentials or host /proc.
pub(super) fn unpack(image: &Path, output: &Path) -> Result<()> {
    sandbox(
        checked_umoci()?,
        image,
        output,
        &["raw", "unpack", "--image", "/image:verified", "/out/rootfs"],
    )
}

// Populate only missing files in the fresh unpack. The immutable image
// is mounted read-only and never linked into the destination.
pub(super) fn fill(image: &Path, output: &Path) -> Result<()> {
    sandbox(
        "/bin/cp",
        image,
        output,
        &[
            "--archive",
            "--reflink=auto",
            "--no-clobber",
            "--",
            "/image/.",
            "/out/rootfs",
        ],
    )
}

fn sandbox(program: &str, image: &Path, output: &Path, args: &[&str]) -> Result<()> {
    let bubblewrap = if Path::new("/usr/local/libexec/roka/userns/bwrap").try_exists()? {
        "/usr/local/libexec/roka/userns/bwrap"
    } else {
        "/usr/bin/bwrap"
    };
    let mut cmd = Command::new(bubblewrap);
    cmd.env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .args([
            "--unshare-net",
            "--unshare-pid",
            "--unshare-uts",
            "--unshare-ipc",
            "--new-session",
            "--die-with-parent",
            "--cap-drop",
            "ALL",
            "--cap-add",
            "CAP_CHOWN",
            "--cap-add",
            "CAP_FOWNER",
            // Preserve setgid on mapped directories after chown. File
            // set-ID bits have been stripped from every admitted layer.
            "--cap-add",
            "CAP_FSETID",
            "--cap-add",
            "CAP_DAC_OVERRIDE",
            "--ro-bind",
            program,
            "/tool",
            "--ro-bind",
            "/lib",
            "/lib",
            "--ro-bind-try",
            "/lib64",
            "/lib64",
            "--dev",
            "/dev",
            "--proc",
            "/proc",
            "--size",
            "16777216",
            "--tmpfs",
            "/tmp",
            "--ro-bind",
        ])
        .arg(image)
        .args(["/image", "--bind"])
        .arg(output)
        .args([
            "/out",
            "--chdir",
            "/out",
            "--setenv",
            "GOMAXPROCS",
            "2",
            "--",
            "/tool",
        ])
        .args(args);
    let mut child = cmd.spawn()?;
    let start = Instant::now();
    use rustix::{
        event::{PollFd, PollFlags, poll},
        process::{Pid, PidfdFlags, pidfd_open},
    };
    let pidfd =
        Pid::from_raw(child.id() as i32).and_then(|pid| pidfd_open(pid, PidfdFlags::empty()).ok());
    let deadline = Duration::from_secs(300);
    loop {
        if let Some(status) = child.try_wait()? {
            return check(status.success(), "sandboxed umoci unpack failed");
        }
        if start.elapsed() >= deadline {
            let _ = child.kill();
            child.wait()?;
            return Err(Error::new(
                ErrorKind::TimedOut,
                "sandboxed umoci unpack timed out",
            ));
        }
        if let Some(fd) = &pidfd {
            let remaining = deadline.saturating_sub(start.elapsed()).try_into().unwrap();
            match poll(&mut [PollFd::new(fd, PollFlags::IN)], Some(&remaining)) {
                Ok(_) | Err(rustix::io::Errno::INTR) => continue,
                Err(_) => (),
            }
        }
        // Retain timeout and reaping on hosts without pidfd support.
        std::thread::sleep(Duration::from_millis(20));
    }
}
