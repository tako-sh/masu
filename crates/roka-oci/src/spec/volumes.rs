//! Only the supervisor can decide when a volume is unreferenced. Its mount
//! gate serializes the final pin check and rename with task creation.
use super::{files::private_dir, parse::identifier};
use std::{fs, path::Path};

fn qualified(name: &str) -> bool {
    identifier(name)
        && name
            .split_once('_')
            .is_some_and(|(p, v)| identifier(p) && identifier(v))
}

pub(crate) fn list(root: &Path) -> Result<Vec<String>, String> {
    private_dir(root)?;
    let mut names = vec![];
    for entry in fs::read_dir(root).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if qualified(&name) && entry.file_type().map_err(|e| e.to_string())?.is_dir() {
            private_dir(&entry.path())?;
            if entry
                .path()
                .join("_data")
                .symlink_metadata()
                .is_ok_and(|meta| meta.is_dir())
            {
                names.push(name);
            }
        }
    }
    names.sort_unstable();
    Ok(names)
}

pub(crate) fn retire(root: &Path, name: &str) -> Result<tempfile::TempDir, String> {
    if !qualified(name) {
        return Err("invalid qualified volume name".into());
    }
    private_dir(root)?;
    let path = root.join(name);
    let file = private_dir(&path)?;
    file.try_lock().map_err(|_| "volume is busy")?;
    if !path
        .join("_data")
        .symlink_metadata()
        .is_ok_and(|meta| meta.is_dir())
    {
        return Err("invalid volume data directory".into());
    }
    let trash = tempfile::tempdir_in(root).map_err(|e| e.to_string())?;
    fs::rename(path, trash.path().join("volume")).map_err(|e| e.to_string())?;
    Ok(trash)
}

#[test]
fn retirement_is_scoped_and_leaves_a_recreated_volume_alone() {
    use std::os::unix::fs::{DirBuilderExt, symlink};
    let _fds = crate::TEST_FDS.blocking_write();
    let temp = tempfile::tempdir().unwrap();
    let root = &temp.path().join("volumes");
    let name = "local_app_db";
    let create = || {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(root.join(name).join("_data"))
            .unwrap()
    };
    create();
    symlink(root.join(name), root.join("local_link")).unwrap();
    assert_eq!(list(root).unwrap(), [name]);
    for invalid in [
        "",
        "../local_app_db",
        "/local_app_db",
        "local_link",
        "local_..",
        "_app",
    ] {
        assert!(retire(root, invalid).is_err());
    }
    let lock = private_dir(&root.join(name)).unwrap();
    lock.lock().unwrap();
    assert!(retire(root, name).is_err());
    drop(lock);
    let trash = retire(root, name).unwrap();
    assert!(list(root).unwrap().is_empty());
    create();
    trash.close().unwrap();
    assert_eq!(list(root).unwrap(), [name]);
}

// Run in the owner namespace so archive IDs are the IDs seen by containers.
// A directory lock also protects the snapshot from a simultaneous mount.
pub(crate) fn backup(root: &Path, name: &str) -> Result<fs::File, String> {
    use std::io::Seek;
    if !qualified(name) {
        return Err("invalid qualified volume name".into());
    }
    private_dir(root)?;
    let path = root.join(name);
    let lock = private_dir(&path)?;
    lock.try_lock().map_err(|_| "volume is busy")?;
    let data = path.join("_data");
    super::files::directory(&data)?;
    let mut file = tempfile::tempfile_in(root).map_err(|e| e.to_string())?;
    {
        let mut archive = tar::Builder::new(&mut file);
        archive.follow_symlinks(false);
        archive.sparse(false);
        archive
            .append_dir_all("_data", data)
            .map_err(|e| e.to_string())?;
        archive.finish().map_err(|e| e.to_string())?;
    }
    file.rewind().map_err(|e| e.to_string())?;
    Ok(file)
}

pub(crate) fn restore(root: &Path, name: &str, mut file: fs::File) -> Result<(), String> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    use std::{
        collections::HashSet,
        io::{self, Read, Seek, SeekFrom},
        os::unix::fs::PermissionsExt,
        path::Component,
    };
    if !qualified(name) {
        return Err("invalid qualified volume name".into());
    }
    private_dir(root)?;
    let destination = root.join(name);
    if destination.try_exists().map_err(|e| e.to_string())? {
        return Err("volume already exists".into());
    }
    let stage = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(root)
        .map_err(|e| e.to_string())?;
    // Accept only complete Roka archives. Validate the entire tree before
    // extraction, including ancestors of links regardless of entry order.
    let unpack = || -> io::Result<()> {
        let mut paths = HashSet::new();
        let mut links = HashSet::new();
        let mut data = false;
        let mut footer = [0; 1024];
        let offset = file.seek(SeekFrom::End(-1024))?;
        file.read_exact(&mut footer)?;
        if offset % 512 != 0 || footer != [0; 1024] {
            return Err(io::Error::other("incomplete volume archive"));
        }
        file.rewind()?;
        for entry in tar::Archive::new(&mut file).entries()? {
            let entry = entry?;
            let path = entry.path()?.into_owned();
            let kind = entry.header().entry_type();
            if !path.starts_with("_data")
                || path
                    .components()
                    .any(|c| !matches!(c, Component::Normal(_)))
                || !(kind.is_dir() || kind.is_file() || kind.is_symlink())
                || !paths.insert(path.clone())
            {
                return Err(io::Error::other("invalid volume archive entry"));
            }
            if kind.is_symlink() {
                links.insert(path.clone());
            }
            if path == Path::new("_data") && kind.is_dir() {
                data = true;
            }
        }
        if !data
            || paths
                .iter()
                .any(|p| p.ancestors().skip(1).any(|a| links.contains(a)))
        {
            return Err(io::Error::other("invalid volume archive tree"));
        }
        file.rewind()?;
        let mut archive = tar::Archive::new(file);
        archive.set_preserve_ownerships(true);
        archive.unpack(stage.path())
    };
    unpack().map_err(|e| e.to_string())?;
    // A concurrent restore or container creation always wins over replacement.
    renameat_with(CWD, stage.path(), CWD, destination, RenameFlags::NOREPLACE)
        .map_err(|e| e.to_string())
}

#[test]
fn volume_archive_roundtrip_is_offline_and_never_clobbers() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let _fds = crate::TEST_FDS.blocking_write();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
    let original = root.join("local_db");
    let data = original.join("_data");
    fs::create_dir_all(&data).unwrap();
    fs::set_permissions(&original, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(data.join("value"), b"backup").unwrap();
    symlink("value", data.join("alias")).unwrap();
    let snapshot = || backup(root, "local_db").unwrap();
    assert!(restore(root, "../bad", snapshot()).is_err());
    assert!(restore(root, "local_db", snapshot()).is_err());
    let short = snapshot();
    short.set_len(512).unwrap();
    assert!(restore(root, "local_new", short).is_err());
    restore(root, "local_new", snapshot()).unwrap();
    let dest = root.join("local_new/_data/alias");
    assert_eq!(fs::read_link(&dest).unwrap(), Path::new("value"));
    assert_eq!(fs::read(dest).unwrap(), b"backup");
    assert_eq!(list(root).unwrap(), ["local_db", "local_new"]);
    let lock = private_dir(&original).unwrap();
    lock.lock().unwrap();
    assert!(backup(root, "local_db").is_err());
}
