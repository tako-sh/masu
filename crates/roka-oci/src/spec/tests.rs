use super::*;
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
};

use crate::service::{self, Service};

fn request() -> Service {
    Service::new("sha256:1", Some("app"))
}

#[test]
fn validate_health_durations_before_launch() {
    let mut app = request();
    app.health.interval = Some("1.5s".into());
    app.health.timeout = Some("500µs".into());
    app.health.start_period = Some("1m0.5s".into());
    assert!(Spec::try_from(app.clone()).is_ok());
    for invalid in ["-1s", "30", "1s bad", "9223372036854775808ns"] {
        app.health.timeout = Some(invalid.into());
        assert!(Spec::try_from(app.clone()).is_err(), "{invalid}");
    }
}

#[test]
fn service_boundaries_and_limits() {
    let mut app = request();
    let mut private = service::Network::named("private".into());
    private.dns = false;
    app.networks.push(private);
    app.networks.push(service::Network::native(
        "gateway".into(),
        "00112233445566778899aabbccddeeff".into(),
    ));
    app.dns.push("10.64.1.1".into());
    app.ports.push(service::PublishedPort {
        host: None,
        target: 80,
    });
    app.mounts
        .push(service::Mount::bind("/srv/project/data", "/data", false).unwrap());
    app.user = Some("1000:1001".into());
    app.umask = Some(7);
    app.limits = service::Limits {
        cpus: Some("2".into()),
        memory: Some("2g".into()),
        swap: Some("2g".into()),
        pids: Some("512".into()),
        nofile: Some(4096),
        ..Default::default()
    };
    app.secrets.push(service::Secret {
        target: "/run/roka-bootstrap.json".into(),
        value: "secret-data".into(),
        uid: 0,
        gid: 0,
        mode: 0o444,
    });
    app.env.push(("TOKEN".into(), "secret-env".into()));
    assert!(!format!("{app:?}").contains("secret"));
    let spec = Spec::try_from(app).unwrap();
    assert_eq!(spec.option("group-add"), Some("keep-groups"));
    assert!(!format!("{spec:?}").contains("secret"));
    let mut record = json!(spec);
    assert_eq!(record["secrets"][0]["name"], "resource0");
    // Records written before typed requests counted environment entries too.
    record["secrets"][0]["name"] = json!("resource42");
    let spec: Spec = serde_json::from_value(record).unwrap();
    assert_eq!(spec.secrets[0].value, "secret-data");
    assert_eq!(spec.env.len(), 1);
    assert_eq!(spec.network.ports[0].host, 0);
    assert_eq!(spec.network.ports[0].target, 80);
    assert!(!spec.network.networks[0].dns);
    assert!(spec.network.networks[1].internal);
    assert!(!spec.network.networks[1].dns);
    assert!(spec.network.networks[1].native_id.is_some());
    assert_eq!(
        limits::resources(&spec).unwrap(),
        json!({
            "cpu":{"period":100000,"quota":200000},
            "memory":{"limit":2147483648_u64,"swap":2147483648_u64},"pids":{"limit":512}
        })
    );
    let image = tempfile::tempdir().unwrap();
    let process = process::process(&spec, image.path(), &json!({"Cmd":["/app"]}), "app").unwrap();
    assert_eq!(process["user"], json!({"uid":1000,"gid":1001,"umask":7}));
    assert_eq!(process["capabilities"]["effective"], json!([]));
    assert_eq!(process["rlimits"][0]["hard"], 4096);
    assert_eq!(process["noNewPrivileges"], true);
    assert!(!process.to_string().contains("secret-data"));
}

#[test]
fn service_uses_explicit_entrypoint_and_image_account() {
    let mut app = request();
    app.volume_project = Some("roka-project".into());
    app.networks.push(service::Network {
        aliases: vec!["database".into(), "db".into()],
        internal: true,
        ipv6: true,
        ..service::Network::named("roka-project_private".into())
    });
    app.mounts.push(service::Mount::Volume {
        source: "roka-project_data".into(),
        target: "/var/lib/db".into(),
        read_only: true,
        nocopy: true,
    });
    app.mounts.push(service::Mount::Tmpfs {
        target: "/tmp".into(),
        read_only: false,
        noexec: false,
        uid: None,
        gid: None,
        size: Some("16m".into()),
        mode: Some(0o1777),
    });
    app.cap_drop.push("ALL".into());
    app.env.push(("TOKEN".into(), "override".into()));
    app.program.entrypoint = Some(vec!["/worker".into()]);
    let spec = Spec::try_from(app).unwrap();
    assert!(spec.mounts[0].read_only && spec.mounts[0].nocopy);
    assert!(spec.mounts[1].tmpfs.contains(&"size=16777216".into()));
    assert_eq!(spec.network.networks[0].aliases, ["database", "db"]);
    assert!(spec.network.networks[0].dns && spec.network.networks[0].ipv6);
    let image = tempfile::tempdir().unwrap();
    let etc = image.path().join("etc");
    fs::create_dir(&etc).unwrap();
    fs::write(etc.join("passwd"), "app:x:123:456::/home/app:/bin/sh\n").unwrap();
    fs::write(etc.join("group"), "staff:x:789:app\n").unwrap();
    let cfg = json!({"User":"app","Cmd":["server"],"Entrypoint":["entrypoint"],
        "WorkingDir":"/app","Env":["FOO=one=two","TOKEN=old"]});
    let p = process::process(&spec, image.path(), &cfg, "test").unwrap();
    assert_eq!(p["args"], json!(["/worker"]));
    assert_eq!(p["cwd"], "/app");
    assert_eq!(
        p["user"],
        json!({"uid":123,"gid":456,"additionalGids":[789]})
    );
    let env = p["env"].as_array().unwrap();
    assert!(env.contains(&json!("TOKEN=override")));
    assert!(env.contains(&json!("FOO=one=two")));
    assert!(env.contains(&json!("HOME=/home/app")));
    assert!(!env.contains(&json!("TOKEN=old")));
    let mut app = request();
    app.user = Some("app:staff".into());
    let mut override_spec = Spec::try_from(app).unwrap();
    override_spec.command = vec!["hello".into()];
    let p = process::process(&override_spec, image.path(), &cfg, "test").unwrap();
    assert_eq!(p["user"], json!({"uid":123,"gid":789}));
    assert_eq!(p["args"], json!(["entrypoint", "hello"]));
}

#[test]
fn malformed_or_untrusted_options_are_rejected() {
    for key in [
        "privileged",
        "security_opt",
        "userns",
        "cap_add",
        "keep_groups",
        "native_id",
    ] {
        let mut value = json!(request());
        value[key] = json!(true);
        assert!(serde_json::from_value::<Service>(value).is_err(), "{key}");
    }
    let reject = |change: fn(&mut Service)| {
        let mut app = request();
        change(&mut app);
        assert!(Spec::try_from(app).is_err());
    };
    reject(|s| s.limits.memory = Some("18446744073709551615g".into()));
    reject(|s| s.limits.shm_size = Some("512oops".into()));
    reject(|s| s.limits.oom_score_adj = Some("1001".into()));
    reject(|s| s.log_bytes = Some(u64::MAX));
    reject(|s| s.workdir = Some("relative".into()));
    reject(|s| s.stop_signal = Some("SIGUNKNOWN".into()));
    reject(|s| s.limits.cpus = Some("NaN".into()));
    reject(|s| s.cap_drop.push("SETUUD".into()));
    reject(|s| s.networks.push(service::Network::named("bad/name".into())));
    reject(|s| {
        s.ports.push(service::PublishedPort {
            host: Some(0),
            target: 80,
        })
    });
    reject(|s| {
        s.ports.push(service::PublishedPort {
            host: None,
            target: 0,
        })
    });
    reject(|s| s.env = vec![("A".into(), "1".into()), ("A".into(), "2".into())]);
    reject(|s| s.labels.push(("sh.roka.managed".into(), "true".into())));
    reject(|s| {
        s.secrets.push(service::Secret {
            target: "/token".into(),
            uid: u32::MAX,
            gid: 0,
            mode: 0o444,
            value: "sensitive".into(),
        })
    });
    reject(|s| s.program.command.push("bad\0value".into()));
    for target in ["/proc", "/data/../etc", "/data/logs", "/data", "/etc/hosts"] {
        let mut app = request();
        app.mounts
            .push(service::Mount::bind("/srv/shared", "/data", false).unwrap());
        app.mounts.push(service::Mount::Tmpfs {
            target: target.into(),
            read_only: false,
            noexec: false,
            uid: None,
            gid: None,
            size: None,
            mode: None,
        });
        assert!(Spec::try_from(app).is_err(), "{target}");
    }
}

#[test]
fn named_volumes_require_an_unambiguous_project() {
    let volume = |project: Option<&str>, source: &str| {
        let mut app = request();
        app.volume_project = project.map(str::to_owned);
        app.mounts.push(service::Mount::Volume {
            source: source.into(),
            target: "/data".into(),
            read_only: false,
            nocopy: false,
        });
        Spec::try_from(app)
    };
    let spec = volume(Some("team-blue"), "team-blue_cache_data").unwrap();
    assert_eq!(spec.mounts[0].source, "team-blue_cache_data");
    // An underscore in the project would give this same directory two owners.
    assert!(volume(Some("team-blue_cache"), "team-blue_cache_data").is_err());
    for project in [
        None,
        Some(""),
        Some(".."),
        Some("mine/other"),
        Some("-mine"),
    ] {
        assert!(volume(project, "mine_db").is_err(), "{project:?}");
    }
    for source in [
        "../shared",
        "theirs_db",
        "mine2_db",
        "mine_../outside",
        "mine_",
        "mine_.hidden",
    ] {
        assert!(volume(Some("mine"), source).is_err(), "{source}");
    }
}

#[test]
fn managed_binds_do_not_follow_host_symlinks() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("demo/files");
    let policy = BindPolicy::parse(
        &json!([{
            "source": root.path().join("*/files"),
            "target": "/data",
            "writable": true
        }])
        .to_string(),
    )
    .unwrap();
    fs::create_dir_all(&path).unwrap();
    let mut bind = Mount {
        target: "/data".into(),
        source: path.display().to_string(),
        ..Default::default()
    };
    assert_eq!(files::managed(&policy, &bind).unwrap(), path);
    fs::remove_dir(&path).unwrap();
    symlink(root.path(), &path).unwrap();
    assert!(files::managed(&policy, &bind).is_err());
    bind.source = root.path().join("demo/other").display().to_string();
    assert!(files::managed(&policy, &bind).is_err());
}

#[test]
fn volume_initialized_once_without_following_links() {
    let images = tempfile::tempdir().unwrap();
    let db = images.path().join("db");
    fs::create_dir(&db).unwrap();
    fs::write(db.join("seed"), "original").unwrap();
    symlink("/etc/passwd", db.join("passwd")).unwrap();
    let root = tempfile::tempdir().unwrap();
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let mut mount = Mount {
        kind: "volume".into(),
        source: "project_db".into(),
        target: "/db".into(),
        ..Default::default()
    };
    let create = |m: &Mount| files::volume(root.path(), images.path(), m).unwrap();
    let data = create(&mount);
    assert_eq!(fs::read_to_string(data.join("seed")).unwrap(), "original");
    assert_eq!(
        fs::read_link(data.join("passwd")).unwrap(),
        Path::new("/etc/passwd")
    );
    fs::write(data.join("seed"), "modified").unwrap();
    assert_eq!(
        fs::read_to_string(create(&mount).join("seed")).unwrap(),
        "modified"
    );
    mount.nocopy = true;
    mount.source = "project_empty".into();
    assert!(create(&mount).read_dir().unwrap().next().is_none());
}

#[test]
fn syscalls_and_capabilities_fail_closed() {
    let profile = seccomp::profile();
    assert_eq!(profile["defaultAction"], "SCMP_ACT_ERRNO");
    let allowed = profile["syscalls"][0]["names"].as_array().unwrap();
    for blocked in [
        "mount",
        "unshare",
        "setns",
        "bpf",
        "ptrace",
        "io_uring_setup",
        "clone",
        "clone3",
        "socket",
        "socketpair",
        "mknod",
        "mknodat",
    ] {
        assert!(!allowed.contains(&json!(blocked)))
    }
    assert_eq!(profile["syscalls"][1]["errnoRet"], libc::ENOSYS);
    let image = tempfile::tempdir().unwrap();
    let mut app = request();
    app.cap_drop.push("CAP_CHOWN".into());
    let spec = Spec::try_from(app).unwrap();
    let p = process::process(&spec, image.path(), &json!({"Cmd":["/app"]}), "test").unwrap();
    let caps = p["capabilities"]["bounding"].as_array().unwrap();
    assert!(caps.contains(&json!("CAP_SETUID")));
    assert!(!caps.contains(&json!("CAP_SYS_ADMIN")));
    assert!(!caps.contains(&json!("CAP_CHOWN")));
}

#[test]
fn secret_files_never_overwrite_an_existing_path() {
    let bundle = tempfile::tempdir().unwrap();
    let write = |name| {
        files::write(
            bundle.path(),
            name,
            b"private",
            rustix::process::geteuid().as_raw(),
            rustix::process::getegid().as_raw(),
            0o440,
        )
    };
    let original = write("secret-0").unwrap();
    assert_eq!(
        fs::metadata(&original).unwrap().permissions().mode() & 0o777,
        0o440
    );
    assert!(write("secret-0").is_err());
    symlink(&original, bundle.path().join("secret-1")).unwrap();
    assert!(write("secret-1").is_err());
    assert_eq!(fs::read(original).unwrap(), b"private");
}

#[test]
fn installer_requires_a_private_cache_and_no_data_mounts() {
    use service::Installation::{Install, Prepared};
    let key = "a".repeat(64);
    let scope = crate::install_scope("project-release");
    let install = |target: &str| Install {
        cache: scope.clone(),
        target: target.into(),
    };
    let mut installer = request();
    installer.installation = Some(install("/work/cache"));
    assert!(Spec::try_from(installer.clone()).is_err());
    installer.job = true;
    let spec = Spec::try_from(installer.clone()).unwrap();
    assert_eq!(spec.option("roka-install-cache"), Some(scope.as_str()));
    assert_eq!(spec.option("roka-install-target"), Some("/work/cache"));
    for target in [
        "",
        "/",
        "relative",
        "/cache/../etc",
        "/work//cache",
        "/proc",
        "/dev/x",
        "/sys",
        "/etc",
        "/etc/hosts",
        "/etc/hostname",
        "/etc/resolv.conf/sub",
    ] {
        let mut bad = installer.clone();
        bad.installation = Some(install(target));
        assert!(Spec::try_from(bad).is_err(), "{target}");
    }
    let mut app = request();
    app.installation = Some(Prepared {
        key: key.clone(),
        scope: scope.clone(),
    });
    let spec = Spec::try_from(app).unwrap();
    assert_eq!(spec.option("roka-prepared"), Some(key.as_str()));
    assert_eq!(spec.option("roka-install-scope"), Some(scope.as_str()));
    assert!(spec.option("roka-install-cache").is_none());
    for invalid in [
        Install {
            cache: "../other".into(),
            target: "/cache".into(),
        },
        Prepared {
            key: "deadbeef".into(),
            scope: scope.clone(),
        },
        Prepared {
            key: key.to_uppercase(),
            scope: scope.clone(),
        },
        Prepared {
            key: key.clone(),
            scope: "../other".into(),
        },
    ] {
        let mut bad = installer.clone();
        bad.installation = Some(invalid);
        assert!(Spec::try_from(bad).is_err());
    }
    let mut mounted = installer.clone();
    mounted
        .mounts
        .push(service::Mount::bind("/srv/project/data", "/data", false).unwrap());
    assert!(Spec::try_from(mounted).is_err());
    let mut published = installer.clone();
    published.ports.push(service::PublishedPort {
        host: None,
        target: 80,
    });
    assert!(Spec::try_from(published).is_err());
    let mut connected = installer.clone();
    connected
        .networks
        .push(service::Network::named("private".into()));
    assert!(Spec::try_from(connected).is_err());
    installer.secrets.push(service::Secret {
        target: "/key".into(),
        value: "secret".into(),
        uid: 0,
        gid: 0,
        mode: 0o400,
    });
    assert!(Spec::try_from(installer).is_err());
}

#[test]
fn mount_and_port_counts_are_bounded() {
    use super::parse::{MAX_MOUNTS, MAX_PORTS};
    let tmpfs = |target: String| service::Mount::Tmpfs {
        target,
        read_only: false,
        noexec: false,
        uid: None,
        gid: None,
        size: None,
        mode: None,
    };
    let mut app = request();
    for index in 0..MAX_MOUNTS {
        app.mounts.push(tmpfs(format!("/m{index}")));
    }
    assert!(Spec::try_from(app).is_ok());

    let mut oversized = request();
    for index in 0..=MAX_MOUNTS {
        oversized.mounts.push(tmpfs(format!("/m{index}")));
    }
    assert!(Spec::try_from(oversized).is_err());

    let mut combined = request();
    for index in 0..MAX_MOUNTS {
        combined.mounts.push(tmpfs(format!("/m{index}")));
    }
    combined.secrets.push(service::Secret {
        target: "/run/secret".into(),
        value: "secret".into(),
        uid: 0,
        gid: 0,
        mode: 0o400,
    });
    assert!(Spec::try_from(combined).is_err());

    let mut ports = request();
    for target in 1..=MAX_PORTS as u16 {
        ports
            .ports
            .push(service::PublishedPort { host: None, target });
    }
    assert!(Spec::try_from(ports).is_ok());
    let mut oversized = request();
    for target in 1..=MAX_PORTS as u16 {
        oversized
            .ports
            .push(service::PublishedPort { host: None, target });
    }
    oversized.ports.push(service::PublishedPort {
        host: None,
        target: MAX_PORTS as u16 + 1,
    });
    assert!(Spec::try_from(oversized).is_err());

    let mut duplicate_host = request();
    for _ in 0..2 {
        duplicate_host.ports.push(service::PublishedPort {
            host: Some(8080),
            target: 80,
        });
    }
    assert!(Spec::try_from(duplicate_host).is_err());
}

#[test]
fn mount_target_overlap_respects_component_boundaries() {
    let bind = |target: &str| service::Mount::bind("/srv/shared", target, false).unwrap();
    let tmpfs = |target: &str| service::Mount::Tmpfs {
        target: target.into(),
        read_only: false,
        noexec: false,
        uid: None,
        gid: None,
        size: None,
        mode: None,
    };
    let mut cases = vec![
        (vec![bind("/data"), bind("/database")], true),
        (vec![bind("/data"), bind("/data/sub")], false),
        (vec![bind("/data/sub"), bind("/data")], false),
        (vec![tmpfs("/data"), bind("/data/sub")], true),
        (vec![bind("/data/sub"), tmpfs("/data")], true),
        (vec![tmpfs("/data"), tmpfs("/data/sub")], true),
        (vec![bind("/data"), bind("/data")], false),
        (
            vec![tmpfs("/data"), bind("/data/sub"), tmpfs("/data/sub/nested")],
            false,
        ),
    ];
    for (mounts, allowed) in cases.drain(..) {
        let mut app = request();
        app.mounts = mounts;
        assert_eq!(Spec::try_from(app).is_ok(), allowed);
    }
}

#[test]
fn peer_listeners_require_explicit_matching_host_and_target() {
    let mut service = request();
    service.peer_address = Some("fd00::ab".parse().unwrap());
    assert!(Spec::try_from(service.clone()).is_err());
    service.ports.push(service::PublishedPort {
        host: None,
        target: 23456,
    });
    assert!(Spec::try_from(service.clone()).is_err());
    service.ports[0].host = Some(23457);
    assert!(Spec::try_from(service.clone()).is_err());
    service.ports[0].host = Some(23456);
    service.peer_address = Some("::1".parse().unwrap());
    assert!(Spec::try_from(service).is_err());
}

#[test]
fn private_gateways_require_valid_identity_and_a_separate_project_network() {
    let project = service::Network::named("app".into());
    let gateway =
        service::Network::native("gateway".into(), "00112233445566778899aabbccddeeff".into());
    let mut service = request();
    service.networks = vec![gateway.clone()];
    assert!(Spec::try_from(service.clone()).is_err());
    service.networks.push(project);
    let spec = Spec::try_from(service.clone()).unwrap();
    assert!(spec.network.networks[1].dns);
    assert!(spec.network.networks[1].native_id.is_none());
    let reject = |change: fn(&mut service::Network)| {
        let mut candidate = service.clone();
        change(&mut candidate.networks[0]);
        assert!(Spec::try_from(candidate).is_err());
    };
    reject(|n| n.native_id = Some("bad".into()));
    reject(|n| n.native_id = Some("F".repeat(32)));
    reject(|n| n.internal = false);
    reject(|n| n.dns = true);
    reject(|n| n.ipv6 = true);
    reject(|n| n.aliases.push("alias".into()));
    reject(|n| n.name = "app".into());
    let mut second = gateway;
    second.name = "another".into();
    service.networks.push(second);
    assert!(Spec::try_from(service).is_err());
}
