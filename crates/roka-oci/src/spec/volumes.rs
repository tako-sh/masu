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
