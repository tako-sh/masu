use super::*;
use std::time::SystemTime;

fn mapping() -> Mapping {
    Mapping {
        uid: "0 1000 1".into(),
        gid: "0 1000 1".into(),
    }
}

fn store(root: &Path) -> Store {
    Store::at(root.join("store"), mapping()).unwrap()
}

fn seed(root: &Path, command: &str) -> io::Result<String> {
    let config = serde_json::to_vec(&json!({
        "architecture":"amd64","os":"linux",
        "rootfs":{"type":"layers","diff_ids":[]},
        "config":{"Cmd":[command],"ExposedPorts":{"8080/tcp":{}}}
    }))?;
    seed_config(root, &config, 1)
}

fn seed_config(root: &Path, config: &[u8], version: u8) -> io::Result<String> {
    let hex = sha(config);
    let path = store(root).objects.join(&hex);
    fs::create_dir_all(path.join("rootfs"))?;
    write(&path.join("config.json"), config)?;
    write(
        &path.join("record.json"),
        &serde_json::to_vec(&Record {
            version,
            mapping: mapping(),
            allocated_bytes: 8192,
            source_digest: format!("sha256:{hex}"),
        })?,
    )?;
    File::open(&path)?.set_modified(SystemTime::UNIX_EPOCH)?;
    Ok(format!("sha256:{hex}"))
}

#[test]
fn only_an_absent_local_tag_is_a_launch_miss() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let id = seed(root, "demo")?;
    let tag = crate::client::local_tag("docker.io/library/demo:latest");
    let cache = TaskImages::default();
    let store = store(root);
    assert!(store.lookup_task(&tag, &cache)?.is_none());
    assert!(store.lookup_task("unknown", &cache).is_err());
    store.alias(&id, &tag)?;
    let image = store.lookup_task(&tag, &cache)?.unwrap();
    assert_eq!(image.id, id);
    fs::remove_file(image.rootfs.parent().unwrap().join("record.json"))?;
    assert!(store.lookup_task(&tag, &cache).is_err());
    assert!(store.lookup_task(&id, &cache).is_err());
    Ok(())
}

#[test]
fn aliases_are_immutable_and_collection_honors_pins_and_open_leases() -> io::Result<()> {
    let _fds = crate::TEST_FDS.blocking_write();
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let id = seed(root, "first")?;
    let other = seed(root, "second")?;
    let alias = "localhost/roka-release:ref";
    store(root).alias(&id, alias)?;
    assert!(store(root).alias(&other, alias).is_err());
    File::open(store(root).alias_path(alias))?.set_modified(SystemTime::UNIX_EPOCH)?;
    store(root).collect(&[alias.to_owned()], None)?;
    let current = store(root).acquire(alias)?;
    assert_eq!(current.id, id);
    assert_eq!(
        current.inspect()["Config"]["ExposedPorts"]["8080/tcp"],
        json!({})
    );
    assert_eq!(current.inspect()["Size"], 8192);
    assert!(store(root).acquire(&other).is_err());
    store(root).collect(&[], None)?;
    assert!(current.rootfs.exists());
    assert!(store(root).collect(&[], Some(alias)).is_err());
    drop(current);
    assert!(
        store(root)
            .collect(std::slice::from_ref(&id), Some(alias))
            .is_err()
    );
    store(root).collect(&[], None)?;
    assert!(store(root).acquire(&id).is_err());
    assert!(!store(root).alias_path(alias).exists());
    Ok(())
}

#[test]
fn listing_and_untagging_preserve_images_leases_and_private_aliases() -> io::Result<()> {
    let _fds = crate::TEST_FDS.blocking_write();
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let first = seed(root, "first")?;
    let second = seed(root, "second")?;
    let release = "localhost/release:v1";
    let a = crate::client::local_tag("demo:a");
    let b = crate::client::local_tag("registry.example:5000/demo:b");
    store(root).alias(&first, &b)?;
    store(root).alias(&first, &a)?;
    store(root).alias(&second, release)?;
    let rows = store(root).list()?;
    assert_eq!(rows.len(), 2);
    assert!(rows[0].id < rows[1].id);
    let row = rows.iter().find(|r| r.id == first).unwrap();
    assert_eq!(row.tags, ["demo:a", "registry.example:5000/demo:b"]);
    assert_eq!(row.allocated_bytes, 8192);
    assert!(
        rows.iter()
            .find(|r| r.id == second)
            .unwrap()
            .tags
            .is_empty()
    );
    for id in [&first, &second] {
        assert!(store(root).collect(&[], Some(id)).is_err());
    }
    store(root).collect(&[], Some(&a))?;
    assert!(store(root).acquire(&a).is_err());
    let lease = store(root).acquire(&b)?;
    assert!(store(root).collect(&[], Some(&b)).is_err());
    drop(lease);
    store(root).collect(&[], Some(&b))?;
    assert_eq!(store(root).acquire(&first)?.id, first);
    assert!(
        store(root)
            .collect(std::slice::from_ref(&first), Some(&first))
            .is_err()
    );
    store(root).collect(&[], Some(&first))?;
    assert!(store(root).acquire(&first).is_err());
    assert_eq!(store(root).acquire(release)?.id, second);
    Ok(())
}

#[test]
fn prune_rechecks_leases_and_retains_all_aliases_recent_images_and_pins() -> io::Result<()> {
    let _fds = crate::TEST_FDS.blocking_write();
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let first = seed(root, "first")?;
    let second = seed(root, "second")?;
    let task = seed(root, "stopped task")?;
    let pinned = seed(root, "external release")?;
    let leased = store(root).acquire(&seed(root, "leased")?)?;
    let recent = seed(root, "just imported")?;
    File::open(store(root).objects.join(&recent[7..]))?.set_modified(SystemTime::now())?;
    let tag = crate::client::local_tag("app:latest");
    let deployment = "localhost/release:v1";
    for name in [tag.as_str(), deployment] {
        store(root).alias(&seed(root, name)?, name)?;
        File::open(store(root).alias_path(name))?.set_modified(SystemTime::UNIX_EPOCH)?;
    }
    let abandoned = store(root).staging.join("incoming-crash");
    fs::create_dir(&abandoned)?;
    let pins = [task.clone()];
    let keep = [pinned.clone()];
    let preview = store(root).prune(&pins, &keep, false)?;
    let mut expected = [first.clone(), second.clone()];
    expected.sort_unstable();
    assert_eq!(
        preview.iter().map(|row| row.id.clone()).collect::<Vec<_>>(),
        expected
    );
    assert!(preview.iter().all(|row| row.allocated_bytes == 8192));
    assert!(store(root).acquire(&first).is_ok());
    assert!(abandoned.exists());

    // The preview is never authority to delete a now-active image.
    let busy = store(root).acquire(&second)?;
    let removed = store(root).prune(&pins, &keep, true)?;
    assert_eq!(removed.len(), 1);
    assert_eq!(removed[0].id, first);
    assert_eq!(removed[0].allocated_bytes, 8192);
    assert!(store(root).acquire(&first).is_err());
    assert!(busy.rootfs.exists() && leased.rootfs.exists() && abandoned.exists());
    for name in [&task[..], &pinned, &recent, &tag, deployment] {
        store(root).acquire(name)?;
    }
    assert!(store(root).prune(&pins, &keep, false)?.is_empty());
    Ok(())
}

#[test]
fn invalid_explicit_pins_and_damaged_records_abort_before_pruning() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let id = seed(root, "candidate")?;
    for missing in ["unknown".to_owned(), "a".repeat(64)] {
        let err = store(root).prune(&[], &[missing], true).unwrap_err();
        assert!(err.to_string().contains("cannot keep image"));
        store(root).acquire(&id)?;
    }
    let old = seed(root, "damaged")?;
    fs::write(
        store(root).objects.join(&old[7..]).join("record.json"),
        b"broken",
    )?;
    assert!(store(root).prune(&[], &[], true).is_err());
    store(root).acquire(&id)?;
    Ok(())
}

#[test]
fn ignores_active_stage_and_counts_hard_links_once() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let active = store(root).stage()?;
    let abandoned = store(root).staging.join("incoming-crash");
    fs::create_dir(&abandoned)?;
    store(root).collect(&[], None)?;
    assert!(active.path().exists());
    assert!(!abandoned.exists());
    let file = active.path().join("a");
    fs::write(&file, vec![42; 16384])?;
    fs::hard_link(&file, active.path().join("b"))?;
    let expected = (active.path().metadata()?.blocks() + file.metadata()?.blocks()) * 512;
    assert_eq!(collect::allocated(active.path())?, expected);
    Ok(())
}

#[test]
fn docker_save_zstd_verifies_config_and_uses_the_original_diff_id() -> io::Result<()> {
    fn append(builder: &mut tar::Builder<File>, name: &str, bytes: &[u8]) -> io::Result<()> {
        let mut h = tar::Header::new_ustar();
        h.set_mode(0o644);
        h.set_uid(0);
        h.set_gid(0);
        h.set_size(bytes.len() as u64);
        builder.append_data(&mut h, name, bytes)
    }
    let mut layer = tar::Builder::new(tempfile::tempfile()?);
    append(&mut layer, "hello", b"hello")?;
    let mut reader = layer.into_inner()?;
    use std::io::Seek;
    reader.rewind()?;
    let mut raw = Vec::new();
    reader.read_to_end(&mut raw)?;
    let config = serde_json::to_vec(&json!({
        "os":"linux","architecture":if cfg!(target_arch="aarch64"){"arm64"}else{"amd64"},
        "rootfs":{"type":"layers","diff_ids":[format!("sha256:{}",sha(&raw))]}
    }))?;
    let mut tar = tar::Builder::new(tempfile::tempfile()?);
    append(
        &mut tar,
        "manifest.json",
        br#"[{"Config":"config.json","RepoTags":[],"Layers":["layers/0.tar"]}]"#,
    )?;
    append(&mut tar, "config.json", &config)?;
    let compressed = zstd::encode_all(&raw[..], 3)?;
    append(&mut tar, "layers/0.tar", &compressed)?;
    let mut file = tar.into_inner()?;
    let dir = tempfile::tempdir()?;
    let layout = dir.path().join("input");
    file.rewind()?;
    assert!(archive::convert(file.try_clone()?, &layout, Some(&"0".repeat(64))).is_err());
    file.rewind()?;
    let manifest = archive::convert(file, &layout, Some(&sha(&config)))?;
    let synthetic = dir.path().join("prepared");
    let (admitted, _transport) = admission::stage(&layout, &synthetic, &manifest, &mapping())?;
    assert_eq!(config, admitted);
    assert_eq!(
        fs::read(synthetic.join("blobs/sha256").join(sha(&raw)))?,
        raw
    );
    // Upgrade a pre-export root in place, including recovery after interrupted
    // metadata publication. Keep the root usable by an already-running task.
    let root = dir.path();
    let id = seed_config(root, &config, 0)?;
    let old = store(root).acquire(&id)?;
    let inode = old.rootfs.metadata()?.ino();
    assert!(archive::save(&old, root).is_err());
    assert!(!store(root).reuse(&id, None)?);
    fs::create_dir(old.rootfs.with_file_name("transport"))?;
    let stage = store(root).stage()?;
    assert_eq!(
        store(root).publish(stage.path(), &layout, &manifest, Some(&id))?,
        id
    );
    drop(stage);
    fs::remove_dir_all(layout)?;
    assert!(store(root).reuse(&id, None)?);
    let image = store(root).acquire(&id)?;
    assert_eq!(image.rootfs.metadata()?.ino(), inode);
    assert_eq!(image.source_digest, manifest);
    assert!(image.allocated_bytes > old.allocated_bytes);
    let mut saved = archive::save(&image, root)?;
    let restored = root.join("restored");
    let pin = archive::convert(saved.try_clone()?, &restored, None)?;
    assert_eq!(manifest, pin);
    let blobs = restored.join("blobs/sha256");
    assert_eq!(fs::read(blobs.join(sha(&compressed)))?, compressed);
    assert_eq!(fs::read(blobs.join(sha(&config)))?, config);
    let (reloaded, _) = admission::stage(&restored, &root.join("again"), &pin, &mapping())?;
    assert_eq!(reloaded, config);
    // Never return a successful archive for damaged content or a partial file.
    saved.set_len(saved.metadata()?.len() - 1024)?;
    saved.rewind()?;
    assert!(archive::convert(saved, &root.join("short"), None).is_err());
    fs::write(
        image
            .rootfs
            .with_file_name("transport")
            .join(sha(&compressed)),
        b"bad",
    )?;
    assert!(archive::save(&image, root).is_err());
    Ok(())
}

// Keep fixture construction inside the image module. Only this test can
// manufacture an Image without going through admission and verification.
#[tokio::test]
#[ignore = "requires a fresh, delegated rootless test anchor and the static Roka probe"]
async fn roka_run_lifecycle() {
    use crate::{data_dir, network::NetworkState, run_dir, spec, task::Task};
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    use std::time::Duration;
    let probe = std::env::var_os("ROKA_TEST_PROBE").unwrap();
    let id = "a".repeat(64);
    let bundle = run_dir().join("tasks").join(&id);
    let net_dir = run_dir().join("networks").join(&id);
    let lower = data_dir().join("fixture");
    assert!(
        !run_dir().exists() && !data_dir().exists(),
        "use an empty test home"
    );
    for path in [
        &bundle,
        &net_dir,
        &lower,
        &crate::volume_root(),
        &data_dir().join("writable"),
        &data_dir().join("logs"),
    ] {
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(path)
            .unwrap();
    }
    fs::write(run_dir().join("owner.pid"), std::process::id().to_string()).unwrap();
    let namespace = net_dir.join("netns");
    File::create_new(&namespace).unwrap();
    let owner = fs::read_link("/proc/self/ns/net").unwrap();
    let mut child = std::process::Command::new("readlink");
    child.arg("/proc/self/ns/net");
    crate::namespaces::attach_new_net(&mut child, &namespace).unwrap();
    let output = child.output().unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim(),
        owner.to_str().unwrap()
    );
    assert_eq!(fs::read_link("/proc/self/ns/net").unwrap(), owner);
    assert_ne!(
        fs::metadata(&namespace).unwrap().ino(),
        fs::metadata("/proc/self/ns/net").unwrap().ino()
    );
    fs::write(
        net_dir.join("ready"),
        fs::metadata(&namespace).unwrap().ino().to_string(),
    )
    .unwrap();
    crate::task::preflight().await.unwrap();
    let network = NetworkState {
        namespace,
        ports: vec![],
        resolv_conf: "nameserver 127.0.0.1".into(),
        hosts: "127.0.0.1 localhost".into(),
        ip: std::net::Ipv4Addr::LOCALHOST,
    };
    fs::copy(probe, lower.join("probe")).unwrap();
    let image = Image {
        id: "fixture".into(),
        rootfs: lower.clone(),
        config: json!({"Cmd":["probe","managed"],"Env":["PATH=/"]}),
        manifest: json!({}),
        source_digest: String::new(),
        allocated_bytes: 0,
        has_transport: false,
        _lease: Arc::new(File::open(lower).unwrap()),
    };
    use crate::service::{Limits, Mount, Secret, Service};
    let mut service = Service::new("fixture", Some("fixture"));
    service.hostname = Some("managed".into());
    service.volume_project = Some("app".into());
    service.mounts = vec![
        Mount::Volume {
            source: "app_cache".into(),
            target: "/cache".into(),
            read_only: false,
            nocopy: false,
        },
        Mount::Tmpfs {
            target: "/run".into(),
            size: Some("1m".into()),
            mode: Some(0o755),
            noexec: true,
            read_only: false,
            uid: None,
            gid: None,
        },
    ];
    service.secrets.push(Secret {
        target: "/run/roka-bootstrap.json".into(),
        value: "token".into(),
        uid: 0,
        gid: 0,
        mode: 0o400,
    });
    service.limits = Limits {
        memory: Some("128m".into()),
        swap: Some("128m".into()),
        memory_reservation: Some("1m".into()),
        cpus: Some("1".into()),
        pids: Some("32".into()),
        nofile: Some(1024),
        ..Default::default()
    };
    service.read_only = true;
    let spec = spec::Spec::try_from(service).unwrap();
    spec::prepare(&spec, &id, &bundle, &image, &network).unwrap();
    let task = Task::new(bundle.clone(), id.clone(), false, None).unwrap();
    let data = crate::volume_root().join("app_cache/_data");
    // Reject a stale namespace receipt, then fail publication after clone.
    // Neither failed attempt may enter application code or block a retry.
    let ready = net_dir.join("ready");
    let inode = fs::read(&ready).unwrap();
    fs::write(&ready, "0").unwrap();
    assert!(task.start().await.is_err());
    fs::write(&ready, inode).unwrap();
    task.remove().await.unwrap();
    let broker = crate::task::interrupt_publication().await.unwrap();
    let failure = task.start().await.unwrap_err();
    assert!(failure.contains("lost roka-run handoff"), "{failure}");
    assert_eq!(fs::metadata(bundle.join(".init")).unwrap().len(), 0);
    assert!(!bundle.join("init").exists());
    assert_eq!(
        rustix::process::waitpgid(broker, rustix::process::WaitOptions::NOHANG).unwrap_err(),
        rustix::io::Errno::CHILD
    );
    assert!(!task.adopt().await.unwrap().running);
    task.remove().await.unwrap();
    fs::write(bundle.join(".init"), "interrupted").unwrap();
    assert!(task.start().await.is_err());
    task.remove().await.unwrap();
    assert!(!data.join("visits").exists());
    let guard = File::open(&bundle).unwrap();
    guard.try_lock().unwrap();
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        drop(guard);
    });
    for iteration in 1..=2 {
        let pid = task.start().await.unwrap().pid;
        assert_eq!(task.start().await.unwrap().pid, pid);
        let limit = task
            .exec(&["probe".into(), "managed-limit".into()])
            .await
            .unwrap();
        assert!(limit.status.success(), "{limit:?}");
        let health = task
            .exec_input(
                &["probe".into(), "managed-health".into()],
                b"input".to_vec(),
            )
            .await
            .unwrap();
        assert!(health.status.success(), "{:?}", health);
        assert_eq!(health.stdout, b"ok\n");
        assert!(
            task.probe(
                &["probe".into(), "managed-tree".into()],
                Duration::from_millis(300)
            )
            .await
            .is_err()
        );
        assert_eq!(fs::read_to_string(data.join("child")).unwrap(), "started");
        fs::remove_file(data.join("child")).unwrap();
        let membership = fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap();
        let group =
            Path::new("/sys/fs/cgroup").join(membership.trim().strip_prefix("0::/").unwrap());
        assert!(!group.join("exec").exists());
        assert_eq!(
            fs::read_to_string(group.join("cgroup.procs"))
                .unwrap()
                .trim(),
            pid.to_string()
        );
        assert!(task.inspect().running);
        fs::write(data.join("stop"), "").unwrap();
        let status = tokio::time::timeout(Duration::from_secs(5), task.wait())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status, 42);
        fs::remove_file(data.join("stop")).unwrap();
        assert_eq!(
            fs::read_to_string(data.join("visits")).unwrap().len(),
            iteration
        );
    }
    task.remove().await.unwrap();

    release.join().unwrap();
    // A short-lived PID 1 can exit before the launcher replies. Exercise
    // the production broker, status collection and deletion on every cycle.
    if let Ok(count) = std::env::var("ROKA_TEST_CYCLES") {
        let count = count.parse::<usize>().unwrap();
        assert!(count > 0);
        fs::write(data.join("stop"), "").unwrap();
        let descriptors = || fs::read_dir("/proc/self/fd").unwrap().count();
        let initial = descriptors();
        let start = std::time::Instant::now();
        let mut elapsed = Vec::with_capacity(count);
        for n in 1..=count {
            let before = std::time::Instant::now();
            task.start().await.unwrap();
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(5), task.wait())
                    .await
                    .unwrap()
                    .unwrap(),
                42
            );
            task.remove().await.unwrap();
            elapsed.push(before.elapsed().as_micros());
            if n % 10000 == 0 || n == count {
                assert_eq!(
                    fs::metadata(data.join("visits")).unwrap().len(),
                    n as u64 + 2
                );
                assert!(!bundle.join("states").join(&id).exists());
                assert!(!bundle.join("init").exists());
                assert!(descriptors() <= initial);
                eprintln!(
                    "{n} cycles in {:?}, {} descriptors",
                    start.elapsed(),
                    descriptors()
                );
            }
        }
        elapsed.sort_unstable();
        for q in [500, 950, 990, 999] {
            eprintln!(
                "p{} = {} us per cycle",
                q as f64 / 10.,
                elapsed[(count * q).div_ceil(1000) - 1]
            );
        }
    }
    spec::cleanup(&bundle).unwrap();
    rustix::mount::unmount(&network.namespace, rustix::mount::UnmountFlags::empty()).unwrap();
    assert!(!bundle.join("states").join(id).exists());
}

#[test]
fn updating_a_cli_tag_keeps_the_running_image_and_pins_the_latest_build() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let first = seed(root, "first")?;
    let second = seed(root, "second")?;
    let tag = crate::client::local_tag("docker.io/library/app:latest");
    store(root).alias(&first, &tag)?;
    let task = store(root).acquire(&tag)?;
    store(root).alias(&second, &tag)?;
    File::open(store(root).alias_path(&tag))?.set_modified(SystemTime::UNIX_EPOCH)?;
    store(root).collect(&[], None)?;
    assert_eq!(task.id, first);
    assert_eq!(store(root).acquire(&tag)?.id, second);
    Ok(())
}

#[test]
fn reuse_requires_the_exact_admitted_config_and_a_complete_rootfs() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let tag = crate::client::local_tag("app:latest");
    let missing = format!("sha256:{}", "a".repeat(64));
    assert!(!store(root).reuse(&missing, Some(&tag))?);
    let id = seed(root, "first")?;
    assert!(store(root).reuse(&id, Some(&tag))?);
    let tag_path = store(root).alias_path(&tag);
    let old = File::open(&tag_path)?;
    assert!(store(root).reuse(&id, Some(&tag))?);
    assert_eq!(old.metadata()?.ino(), fs::metadata(&tag_path)?.ino());
    assert!(store(root).reuse(&id, Some("immutable")).is_err());
    let new = seed(root, "second")?;
    assert!(store(root).reuse(&new, Some(&tag))?);
    assert_eq!(store(root).acquire(&tag)?.id, new);
    let path = store(root).acquire(&new)?.rootfs;
    fs::remove_dir(path)?;
    assert!(store(root).reuse(&new, None).is_err());
    Ok(())
}

#[test]
fn task_metadata_follows_tags_verifies_disk_and_does_not_pin_images() -> io::Result<()> {
    let _fds = crate::TEST_FDS.blocking_write();
    let dir = tempfile::tempdir()?;
    let id = seed(dir.path(), "one")?;
    let other = seed(dir.path(), "two")?;
    let alias = crate::client::local_tag("test:latest");
    let cache = TaskImages::default();
    let load = |key: &str| store(dir.path()).load_shared(key, Some(&cache));
    store(dir.path()).alias(&id, &alias)?;
    let first = load(&alias)?;
    assert!(Arc::ptr_eq(&first, &load(&id)?));
    store(dir.path()).alias(&other, &alias)?;
    assert_eq!(load(&alias)?.id, other);
    assert_eq!(first.id, id);
    fs::write(first.rootfs.parent().unwrap().join("config.json"), b"{}")?;
    assert!(load(&id).is_err());
    drop(first);
    assert!(cache.0.lock().unwrap()[&id[7..]].upgrade().is_none());
    Ok(())
}

#[test]
fn stored_image_satisfies_a_pull_of_its_manifest_digest() -> io::Result<()> {
    let _fds = crate::TEST_FDS.blocking_write();
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let config = serde_json::to_vec(&json!({
        "architecture":"amd64","os":"linux",
        "rootfs":{"type":"layers","diff_ids":[]}
    }))?;
    let id = seed_config(root, &config, 1)?;
    let digest = format!("sha256:{}", sha(&config));
    let store = store(root);
    assert_eq!(store.find_pulled(&digest, "amd64")?, Some(id.clone()));
    assert_eq!(store.find_pulled(&digest, "arm64")?, None);
    assert_eq!(store.find_pulled("sha256:missing", "amd64")?, None);
    // Images without a stored transport are upgraded by the normal path.
    fs::write(
        store.objects.join(parse_id(&id)?).join("record.json"),
        serde_json::to_vec(&Record {
            version: 0,
            mapping: mapping(),
            allocated_bytes: 8192,
            source_digest: digest.clone(),
        })?,
    )?;
    assert_eq!(store.find_pulled(&digest, "amd64")?, None);
    Ok(())
}

#[tokio::test]
async fn pulls_share_only_a_live_pinned_transfer() {
    let key = "amd64:registry/example@sha256:first";
    let first = in_flight(key.into());
    let second = in_flight(key.into());
    assert!(Arc::ptr_eq(&first, &second));
    assert!(!Arc::ptr_eq(
        &first,
        &in_flight("amd64:registry/example@sha256:second".into())
    ));
    first.set(Err("transfer failed".into())).unwrap();
    assert!(second.get().unwrap().is_err());
    drop((first, second));
    assert!(in_flight(key.into()).get().is_none());
}

#[test]
fn runtime_platforms_are_strict_and_foreign_images_require_guest_support() {
    let host = runtime_architecture(None).unwrap();
    assert_eq!(
        runtime_architecture(Some(&format!("linux/{host}"))).unwrap(),
        host
    );
    for unknown in ["linux/amd64/v9", "linux/arm", "darwin/arm64", "x86_64"] {
        assert!(runtime_architecture(Some(unknown)).is_err());
    }
    if !roka_dns::enabled() {
        let other = if host == "amd64" {
            "linux/arm64"
        } else {
            "linux/amd64"
        };
        assert!(runtime_architecture(Some(other)).is_err());
    }
}
