//! Install the packaged executables and user units through a single stable link.
use crate::Result;
use std::env;
use std::fs::{self, File};
use std::io::ErrorKind;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

const BINARIES: [&str; 3] = ["roka", "roka-runtime", "roka-run"];
const SERVICE: &str = "roka-runtime.service";
const NETWORK: &str = "roka-runtime-network.service";
const UNITS: [(&str, &str); 3] = [
    (SERVICE, include_str!("../systemd/roka-runtime.service")),
    (
        NETWORK,
        include_str!("../systemd/roka-runtime-network.service"),
    ),
    (
        "roka-runtime-anchor.service",
        include_str!("../systemd/roka-runtime-anchor.service"),
    ),
];

fn systemctl(args: &[&str]) -> Result<()> {
    let status = Command::new("systemctl")
        .arg("--user")
        .args(args)
        .status()?;
    if !status.success() {
        return Err(format!("systemctl --user {} failed", args.join(" ")).into());
    }
    Ok(())
}

fn restart(upgrade: bool) -> Result<()> {
    systemctl(&["daemon-reload"])?;
    if upgrade {
        // Each explicit switch needs a fresh start budget. A failed candidate
        // may already have exhausted it before we restore the previous files.
        // An inactive, unloaded unit may have no counter to reset.
        let _ = systemctl(&["reset-failed", SERVICE, NETWORK]);
    }
    // Switch the broker and supervisor in one ordered systemd transaction.
    // The separate namespace anchor must outlive both, including rollback.
    systemctl(&["restart", NETWORK, SERVICE])
}

fn check_manager() -> Result<()> {
    // A failed first start must never stop a pre-existing service.
    let manager = Command::new("systemctl")
        .args([
            "--user",
            "list-units",
            "--no-legend",
            "--plain",
            "--no-pager",
        ])
        .args(UNITS.iter().map(|(name, _)| *name))
        .output()
        .map_err(|e| format!("checking the systemd user manager: {e}"))?;
    if !manager.status.success() {
        return Err(format!(
            "check the systemd user session: {}",
            String::from_utf8_lossy(&manager.stderr).trim()
        )
        .into());
    }
    if !manager.stdout.trim_ascii().is_empty() {
        return Err("existing Roka services found. Follow the system-wide upgrade instructions or migrate the old units first".into());
    }
    Ok(())
}

fn activate(links: &[(PathBuf, PathBuf)], stage: &Path, current: &Path) -> Result<Vec<PathBuf>> {
    let mut created = Vec::new();
    let mut setup = || -> Result<()> {
        for (link, target) in links {
            if fs::read_link(link).as_ref().ok() == Some(target) {
                continue;
            }
            symlink(target, link).map_err(|e| {
                format!(
                    "cannot install {}: {e}. Move any existing file first",
                    link.display()
                )
            })?;
            created.push(link.clone());
        }
        symlink(stage, stage.join("activate"))?;
        fs::rename(stage.join("activate"), current)?;
        Ok(())
    };
    if let Err(error) = setup() {
        for link in created {
            let _ = fs::remove_file(link);
        }
        return Err(error);
    }
    Ok(created)
}

pub(crate) fn install() -> Result<()> {
    if unsafe { libc::geteuid() } == 0 {
        return Err("run as the user who owns the runtime, without sudo".into());
    }
    let home = PathBuf::from(env::var_os("HOME").ok_or("missing HOME")?);
    let config = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| home.join(".config"));
    // The supervisor passes the executable path to systemd-run as a literal.
    if !home.is_absolute()
        || !home
            .as_os_str()
            .as_encoded_bytes()
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(b))
    {
        return Err("HOME must be an absolute path using letters, digits, /, ., _ or -".into());
    }
    let package = env::current_exe()?;
    let source = package.parent().ok_or("missing executable directory")?;
    let bin = home.join(".local/bin");
    let units = config.join("systemd/user");
    let base = home.join(".local/lib/roka");
    let current = base.join("current");
    fs::create_dir_all(&base)?;
    let lock = File::open(&base)?;
    lock.try_lock()
        .map_err(|_| "another Roka installation is in progress")?;
    let previous = match fs::read_link(&current) {
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Ok(dir)
            if dir.parent() == Some(&base)
                && dir
                    .file_name()
                    .is_some_and(|name| name.as_encoded_bytes().starts_with(b"release-")) =>
        {
            Some(dir)
        }
        _ => return Err(format!("refusing to replace {}", current.display()).into()),
    };
    if previous.is_none() {
        check_manager()?;
    }
    let stage = tempfile::Builder::new()
        .prefix("release-")
        .tempdir_in(&base)?;
    let mut links = Vec::new();
    // The Docker API is optional. Installing its executable never starts a
    // listener or changes the user's Docker context.
    let adapter = source
        .join("roka-docker")
        .is_file()
        .then_some("roka-docker");
    for name in BINARIES.into_iter().chain(adapter) {
        let src = source.join(name);
        let dest = stage.path().join(name);
        fs::copy(&src, &dest).map_err(|e| {
            format!(
                "copying {}: {e}. Extract the complete Linux package first",
                src.display()
            )
        })?;
        fs::set_permissions(dest, fs::Permissions::from_mode(0o755))?;
        links.push((bin.join(name), current.join(name)));
    }
    let helper = "/usr/local/libexec/roka/userns/unshare";
    for (name, contents) in UNITS {
        let mut contents = contents.replace("/usr/local/bin/", "%h/.local/bin/");
        if Path::new(helper).is_file() {
            contents = contents.replace("/usr/bin/unshare", helper);
        }
        fs::write(stage.path().join(name), contents)?;
        links.push((units.join(name), current.join(name)));
    }
    // Keep enablement pointing at the stable unit across swaps. systemctl
    // enable resolves the symlink and pins the individual release directory.
    let wants = units.join("default.target.wants");
    links.push((wants.join(SERVICE), units.join(SERVICE)));
    fs::create_dir_all(&bin)?;
    fs::create_dir_all(wants)?;
    if let Some(dir) = &previous {
        symlink(dir, stage.path().join("restore"))?;
    }
    let created = activate(&links, stage.path(), &current)?;
    let started = restart(previous.is_some());
    // Print host diagnostics even if a missing prerequisite blocked startup.
    let doctor = Command::new(bin.join("roka")).arg("doctor").status();
    if started.is_err() || !doctor.is_ok_and(|status| status.success()) {
        if let Err(error) = started {
            eprintln!("{error}");
        }
        if previous.is_some() {
            fs::rename(stage.path().join("restore"), &current)?;
            restart(true)
                .map_err(|e| format!("previous files restored, supervisor restart failed: {e}"))?;
            return Err("installation failed, restored the previous release".into());
        }
        let _ = systemctl(&["stop", SERVICE, NETWORK, UNITS[2].0]);
        fs::remove_file(&current)?;
        for link in created {
            fs::remove_file(link)?;
        }
        systemctl(&["daemon-reload"])?;
        return Err("installation failed. Check the doctor report and systemd user journal".into());
    }
    let active = stage.keep();
    if let Some(dir) = previous {
        fs::remove_file(active.join("restore"))?;
        fs::remove_dir_all(dir)?;
    }
    println!(
        "Installed Roka for this user. Put {} first on PATH.",
        bin.display()
    );
    Ok(())
}
