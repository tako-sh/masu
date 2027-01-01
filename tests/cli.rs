//! Exercise the real CLI across a temporary Unix socket, without a running
//! user manager. The runtime crate tests the other side of the protocol.
#![cfg(target_os = "linux")]

use serde_json::{Value, json};
use std::{fs, os::unix::fs::PermissionsExt, path::Path};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    process::Command,
    time::{Duration, timeout},
};

fn cli(home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_roka"));
    cmd.env("XDG_RUNTIME_DIR", home)
        .env("HOME", home)
        .kill_on_drop(true);
    cmd
}

async fn respond(socket: &UnixListener, handler: impl FnOnce(Value) -> Value) {
    respond_raw(socket, |msg| json!({"Ok":handler(msg)})).await
}

async fn request(socket: &UnixListener) -> (UnixStream, Value) {
    timeout(Duration::from_secs(10), async {
        let (mut stream, _) = socket.accept().await.unwrap();
        let len = stream.read_u32().await.unwrap();
        assert!(len < 1024 * 1024);
        let mut buf = vec![0; len as usize];
        stream.read_exact(&mut buf).await.unwrap();
        (stream, serde_json::from_slice(&buf).unwrap())
    })
    .await
    .expect("CLI request timed out")
}

async fn reply(stream: &mut UnixStream, response: Value) {
    try_reply(stream, response).await.unwrap();
}

async fn try_reply(stream: &mut UnixStream, response: Value) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(&response).unwrap();
    stream.write_u32(bytes.len() as u32).await?;
    stream.write_all(&bytes).await
}

async fn respond_raw(socket: &UnixListener, handler: impl FnOnce(Value) -> Value) {
    let (mut stream, message) = request(socket).await;
    reply(&mut stream, handler(message)).await;
}

#[tokio::test]
async fn remote_only_requires_push_and_excludes_local_output() {
    let temp = tempfile::tempdir().unwrap();
    for args in [
        vec![],
        vec!["--push", "localhost:1/demo:v1", "--load"],
        vec!["--push", "localhost:1/demo:v1", "--oci", "layout"],
        vec!["--push", "localhost:1/demo:v1", "--docker-tar", "image.tar"],
        vec!["--push", "localhost:1/demo:v1", "--bundle", "bundle"],
    ] {
        let output = cli(temp.path())
            .current_dir(temp.path())
            .args(["build", "--remote-only"])
            .args(args)
            .output()
            .await
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains("--remote-only"), "{error}");
    }
}

#[tokio::test]
async fn build_secrets_resolve_files_and_environment_without_logging_values() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    fs::create_dir(home.join("app")).unwrap();
    fs::write(home.join("input"), b"private file").unwrap();
    fs::write(
        home.join("app/Dockerfile"),
        "FROM scratch\nRUN --mount=type=secret,id=file,required \
         --mount=type=secret,id=env,env=KEY,required \
         --mount=type=secret,target=/secrets/missing,required true\n",
    )
    .unwrap();
    let output = cli(home)
        .current_dir(home)
        .env("ROKA_TEST_VALUE", "private env")
        .args([
            "build",
            "app",
            "--oci",
            "output",
            "--secret",
            "id=file,src=input",
            "--secret",
            "id=env,env=ROKA_TEST_VALUE",
        ])
        .output()
        .await
        .unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(error.contains("required build secret 'missing'"), "{error}");
    assert!(!error.contains("private"), "{error}");
    for invalid in [
        "id=token,src=input,env=VAR",
        "id=../x",
        "env=VAR",
        "id=foo,typo=x",
    ] {
        let output = cli(home)
            .current_dir(home)
            .args(["build", "app", "--oci", "output", "--secret", invalid])
            .output()
            .await
            .unwrap();
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains("--secret expects"), "{error}");
    }
}

#[tokio::test]
async fn build_compression_selects_the_oci_layer_format() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let context = home.join("app");
    fs::create_dir(&context).unwrap();
    fs::write(
        context.join("Dockerfile"),
        "FROM scratch\nCOPY hello /hello\n",
    )
    .unwrap();
    fs::write(context.join("hello"), "hello").unwrap();
    for encoding in ["gzip", "zstd"] {
        let output = cli(home)
            .current_dir(home)
            .args(["build", "app", "--oci", "layout", "--compression", encoding])
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let read = |path| serde_json::from_slice::<Value>(&fs::read(path).unwrap()).unwrap();
        let index = read(home.join("layout/index.json"));
        let digest = index["manifests"][0]["digest"].as_str().unwrap();
        let manifest = read(
            home.join("layout/blobs/sha256")
                .join(digest.strip_prefix("sha256:").unwrap()),
        );
        assert_eq!(
            manifest["layers"][0]["mediaType"],
            format!("application/vnd.oci.image.layer.v1.tar+{encoding}")
        );
    }
}

#[tokio::test]
async fn multi_platform_build_requires_a_single_registry_output() {
    let temp = tempfile::tempdir().unwrap();
    let platforms = "linux/amd64,linux/arm64";
    for args in [
        vec![],
        vec!["--push", "localhost:1/demo:v1", "--load"],
        vec!["--push", "localhost:1/demo:v1", "--oci", "layout"],
    ] {
        let output = cli(temp.path())
            .current_dir(temp.path())
            .args(["build", "--platform", platforms])
            .args(args)
            .output()
            .await
            .unwrap();
        assert!(!output.status.success());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(
            error.contains("multiple platforms require --push"),
            "{error}"
        );
        assert!(!temp.path().join("layout").exists());
    }
}

#[tokio::test]
async fn build_and_run_use_the_same_local_tag_and_forward_literal_arguments() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let runtime = home.join("roka-oci");
    let context = home.join("app");
    fs::create_dir(&runtime).unwrap();
    fs::create_dir(&context).unwrap();
    fs::write(
        context.join("Dockerfile"),
        "FROM scratch\nCOPY hello /hello\nCMD [\"/hello\"]\n",
    )
    .unwrap();
    fs::write(context.join("hello"), "hello").unwrap();
    let socket = UnixListener::bind(runtime.join("control.sock")).unwrap();
    let mut build = cli(home);
    build.args(["build", "-t", "demo"]).arg(&context);
    let mut image = String::new();
    let tag = "tag:docker.io/library/demo:latest";
    let load = async {
        respond(&socket, |msg| {
            image = msg["ReuseImage"][0].as_str().unwrap().to_owned();
            assert_eq!(msg, json!({"ReuseImage":[image,tag]}));
            Value::Bool(false)
        })
        .await;
        respond(&socket, |msg| {
            let layout = Path::new(msg["ImportLayout"][0].as_str().unwrap());
            let manifest = msg["ImportLayout"][1]
                .as_str()
                .unwrap()
                .strip_prefix("sha256:")
                .unwrap();
            assert!(layout.join("blobs/sha256").join(manifest).is_file());
            assert_eq!(msg["ImportLayout"][2], image);
            assert!(image.starts_with("sha256:"));
            json!(image)
        })
        .await;
        respond(&socket, |msg| {
            assert_eq!(msg, json!({"Tag":[image,tag]}));
            Value::Null
        })
        .await;
    };
    let (status, ()) = tokio::join!(build.output(), load);
    let output = status.unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let reuse = respond(&socket, |msg| {
        assert_eq!(msg, json!({"ReuseImage":[image,tag]}));
        Value::Bool(true)
    });
    let (status, ()) = timeout(Duration::from_secs(10), async {
        tokio::join!(build.output(), reuse)
    })
    .await
    .unwrap();
    assert!(status.unwrap().status.success());

    let id = "a".repeat(64);
    write_log(home, &id, "stdout.log", 1024, b"hello\n");
    write_log(home, &id, "stderr.log", 1024, b"warning\n");
    let mut run = cli(home);
    run.args([
        "run",
        "--rm",
        "--name",
        "demo",
        "-p",
        "8080:80",
        "demo:latest",
        "echo",
        "--rm",
        "a b",
    ]);
    let serve = async {
        respond(&socket, |msg| {
            assert_eq!(msg["Launch"]["protocol"], 3);
            assert_eq!(msg["Launch"]["auto_remove"], true);
            let request = &msg["Launch"]["service"];
            assert_eq!(request["image"], tag);
            assert_eq!(
                request["program"]["command"],
                json!(["echo", "--rm", "a b"])
            );
            assert_eq!(request["ports"], json!([{"host":8080,"target":80}]));
            json!({"Started": id})
        })
        .await;
        for (request, reply) in [("Wait", json!(17)), ("RemoveStopped", Value::Null)] {
            respond(&socket, |msg| {
                assert_eq!(msg, json!({request:id}));
                reply
            })
            .await;
        }
    };
    let (status, ()) = tokio::join!(run.output(), serve);
    let output = status.unwrap();
    assert_eq!(output.status.code(), Some(17), "{output:?}");
    assert_eq!(output.stdout, b"hello\n");
    assert_eq!(output.stderr, b"warning\n");
}

fn write_log(home: &Path, id: &str, name: &str, capacity: usize, bytes: &[u8]) {
    let logs = home.join(".local/share/roka-runtime/logs").join(id);
    fs::create_dir_all(&logs).unwrap();
    let path = logs.join(name);
    let first = bytes.len().saturating_sub(capacity);
    let mut data = Vec::new();
    for word in [capacity, first, bytes.len()] {
        data.extend((word as u64).to_le_bytes());
    }
    data.extend_from_slice(&bytes[first..]);
    data[24..].rotate_right(first % capacity);
    fs::write(&path, data).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

fn empty_logs(home: &Path, id: &str) {
    write_log(home, id, "stdout.log", 1024, b"");
    write_log(home, id, "stderr.log", 1024, b"");
}

#[tokio::test]
async fn foreground_warns_about_overwritten_bytes_but_retained_logs_stay_quiet() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let runtime = home.join("roka-oci");
    fs::create_dir(&runtime).unwrap();
    let socket = UnixListener::bind(runtime.join("control.sock")).unwrap();
    let id = "b".repeat(64);
    write_log(home, &id, "stdout.log", 4, b"missingout\n");
    write_log(home, &id, "stderr.log", 4, b"!err\n");

    let serve = async {
        respond(&socket, |msg| {
            assert!(msg.get("Launch").is_some());
            json!({"Started":id})
        })
        .await;
        respond(&socket, |msg| {
            assert_eq!(msg, json!({"Wait":id}));
            json!(42)
        })
        .await;
    };
    let mut run = cli(home);
    run.args(["run", "demo"]);
    let (output, ()) = tokio::join!(run.output(), serve);
    let output = output.unwrap();
    assert_eq!(output.status.code(), Some(42));
    assert_eq!(output.stdout, b"out\n");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.starts_with("err\nwarning:"));
    assert!(stderr.contains("skipped 7 bytes of stdout"));
    assert!(stderr.contains("skipped 1 byte of stderr"));

    let mut logs = cli(home);
    logs.args(["logs", "demo"]);
    let resolve = respond(&socket, |msg| {
        assert_eq!(msg, json!({"ResolveTask":"demo"}));
        json!(id)
    });
    let (output, ()) = tokio::join!(logs.output(), resolve);
    let output = output.unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"out\n");
    assert_eq!(output.stderr, b"err\n");
}

#[tokio::test]
async fn foreground_interrupt_cancels_a_pull_but_finishes_an_inflight_launch() {
    for phase in ["initial", "pull", "pinned"] {
        let temp = tempfile::tempdir().unwrap();
        let runtime = temp.path().join("roka-oci");
        fs::create_dir(&runtime).unwrap();
        let socket = UnixListener::bind(runtime.join("control.sock")).unwrap();
        let id = "a".repeat(64);
        empty_logs(temp.path(), &id);
        let mut child = cli(temp.path())
            .args(["run", "--rm", "demo"])
            .spawn()
            .unwrap();
        if phase != "initial" {
            respond(&socket, |msg| {
                assert!(msg.get("Launch").is_some());
                json!("MissingTag")
            })
            .await;
        }
        if phase == "pinned" {
            respond(&socket, |msg| {
                assert!(msg.get("Pull").is_some());
                json!(format!("sha256:{}", "b".repeat(64)))
            })
            .await;
            respond(&socket, |msg| {
                assert!(msg.get("Tag").is_some());
                Value::Null
            })
            .await;
        }
        let (mut stream, msg) = request(&socket).await;
        let pid = child.id().unwrap() as libc::pid_t;
        // SAFETY: the process is our own live child, waiting for this reply.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGINT) }, 0);
        if phase == "pull" {
            assert!(msg.get("Pull").is_some());
            let status = timeout(Duration::from_secs(5), child.wait())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(status.code(), Some(130));
            assert!(
                timeout(Duration::from_millis(20), socket.accept())
                    .await
                    .is_err()
            );
            continue;
        }
        assert_eq!(msg["Launch"]["auto_remove"], true);
        // The CLI must keep the original Launch socket open while interrupted.
        assert!(
            timeout(Duration::from_millis(50), stream.read_u8())
                .await
                .is_err()
        );
        reply(&mut stream, json!({"Ok":{"Started":id}})).await;
        for (expected, response) in [
            (json!({"Stop":[id,10]}), Value::Null),
            (json!({"Wait":id}), json!(143)),
            (json!({"RemoveStopped":id}), Value::Null),
        ] {
            respond(&socket, |msg| {
                assert_eq!(msg, expected);
                response
            })
            .await;
        }
        let status = timeout(Duration::from_secs(5), child.wait())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status.code(), Some(143));
    }
}

#[tokio::test]
async fn auto_remove_distinguishes_unknown_exit_from_a_program_failure() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let runtime = home.join("roka-oci");
    fs::create_dir(&runtime).unwrap();
    let socket = UnixListener::bind(runtime.join("control.sock")).unwrap();
    let id = "c".repeat(64);
    empty_logs(home, &id);
    for (reply, message) in [
        (json!({"Ok": -1}), "outcome is unknown"),
        (json!({"Ok": 1}), ""),
        (
            json!({"Err": "task observer disappeared"}),
            "task observer disappeared",
        ),
        (
            json!({"Err": "Roka runtime: observer refused"}),
            "Roka runtime: observer refused",
        ),
    ] {
        let mut cmd = cli(home);
        cmd.args(["run", "--rm", "example"]);
        let serve = async {
            respond(&socket, |msg| {
                assert_eq!(msg["Launch"]["auto_remove"], true);
                json!({"Started": id})
            })
            .await;
            // Only an interrupted transport should cause another Wait,
            // regardless of the daemon's choice of diagnostic wording.
            let (dropped, msg) = request(&socket).await;
            assert_eq!(msg, json!({"Wait":id}));
            drop(dropped);
            respond_raw(&socket, |msg| {
                assert_eq!(msg, json!({"Wait":id}));
                reply.clone()
            })
            .await;
            // A failed observer must leave the running task to the daemon.
            if reply.get("Ok").is_some() {
                respond(&socket, |msg| {
                    assert_eq!(msg, json!({"RemoveStopped":id}));
                    Value::Null
                })
                .await;
            }
        };
        let (output, ()) = timeout(Duration::from_secs(10), async {
            tokio::join!(cmd.output(), serve)
        })
        .await
        .unwrap();
        let output = output.unwrap();
        assert_eq!(output.status.code(), Some(1));
        if message.is_empty() {
            assert!(output.stderr.is_empty());
        } else {
            assert!(String::from_utf8_lossy(&output.stderr).contains(message));
        }
    }
}

#[tokio::test]
async fn rm_requests_guarded_removal_and_never_falls_back_to_force() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = temp.path().join("roka-oci");
    fs::create_dir(&runtime).unwrap();
    let socket = UnixListener::bind(runtime.join("control.sock")).unwrap();
    let mut cmd = cli(temp.path());
    cmd.args(["rm", "web"]);
    let id = "a".repeat(64);
    let serve = async {
        respond(&socket, |msg| {
            assert_eq!(msg, json!({"ResolveTask":"web"}));
            json!(id)
        })
        .await;
        respond_raw(&socket, |msg| {
            assert_eq!(msg, json!({"RemoveStopped":id}));
            json!({"Err":"stop the container before removing it"})
        })
        .await;
    };
    let (output, ()) = timeout(Duration::from_secs(10), async {
        tokio::join!(cmd.output(), serve)
    })
    .await
    .unwrap();
    let output = output.unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("stop the container"));
}

#[tokio::test]
async fn only_a_missing_tag_triggers_a_pull_and_create_by_digest() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = temp.path().join("roka-oci");
    fs::create_dir(&runtime).unwrap();
    let socket = UnixListener::bind(runtime.join("control.sock")).unwrap();
    let mut cmd = cli(temp.path());
    cmd.args(["run", "-d", "--name", "web", "demo"]);
    let tag = "tag:docker.io/library/demo:latest";
    let digest = format!("sha256:{}", "a".repeat(64));
    let id = "b".repeat(64);
    let serve = async {
        respond(&socket, |msg| {
            assert_eq!(msg["Launch"]["service"]["image"], tag);
            assert_eq!(msg["Launch"]["auto_remove"], false);
            json!("MissingTag")
        })
        .await;
        respond(&socket, |msg| {
            assert_eq!(msg, json!({"Pull":["docker.io/library/demo:latest",null]}));
            json!(digest)
        })
        .await;
        respond(&socket, |msg| {
            assert_eq!(msg, json!({"Tag":[digest, tag]}));
            Value::Null
        })
        .await;
        respond(&socket, |msg| {
            assert_eq!(msg["Launch"]["service"]["image"], digest);
            assert_eq!(msg["Launch"]["service"]["name"], "web");
            json!({"Started": id})
        })
        .await;
    };
    let (status, ()) = tokio::join!(cmd.output(), serve);
    assert_eq!(status.unwrap().stdout, format!("{id}\n").as_bytes());

    for reason in ["Container name already in use", "image not found"] {
        let reject = respond_raw(&socket, |msg| {
            assert_eq!(msg["Launch"]["service"]["image"], tag);
            json!({"Err":reason})
        });
        let (status, ()) = timeout(Duration::from_secs(10), async {
            tokio::join!(cmd.output(), reject)
        })
        .await
        .unwrap();
        let output = status.unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains(reason));
    }
}

#[tokio::test]
async fn ps_requests_a_compact_filtered_view_and_sorts_by_name() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = temp.path().join("roka-oci");
    fs::create_dir(&runtime).unwrap();
    let socket = UnixListener::bind(runtime.join("control.sock")).unwrap();
    for all in [false, true] {
        let mut cmd = cli(temp.path());
        cmd.arg("ps");
        if all {
            cmd.arg("-a");
        }
        let serve = respond(&socket, |msg| {
            assert_eq!(msg, json!({"Ps":{"all":all}}));
            let mut rows = vec![json!({
                "id":"a".repeat(64), "name":"web", "image":"demo",
                "state":"running", "ports":[[8080,80]]
            })];
            if all {
                rows.push(json!({
                    "id":"b".repeat(64), "name":"api", "image":"demo:v2",
                    "state":"exited", "ports":[]
                }));
            }
            Value::Array(rows)
        });
        let (output, ()) = tokio::join!(cmd.output(), serve);
        let output = output.unwrap();
        assert!(output.status.success(), "{output:?}");
        let table = String::from_utf8(output.stdout).unwrap();
        let mut rows = table.lines().skip(1);
        if all {
            let api = rows.next().unwrap();
            assert!(api.contains("api") && api.contains("exited") && api.contains("demo:v2"));
        }
        let web = rows.next().unwrap();
        assert!(
            web.starts_with("aaaaaaaaaaaa ") && web.contains("web") && web.ends_with("8080->80")
        );
        assert_eq!(rows.next(), None);
    }
}

#[tokio::test]
async fn image_prune_defaults_to_preview_and_forwards_all_explicit_pins() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = temp.path().join("roka-oci");
    fs::create_dir(&runtime).unwrap();
    let socket = UnixListener::bind(runtime.join("control.sock")).unwrap();
    let id = format!("sha256:{}", "b".repeat(64));
    let rollback = format!("sha256:{}", "a".repeat(64));
    for apply in [false, true] {
        let mut cmd = cli(temp.path());
        cmd.args(["image", "prune"]);
        let mut keep = vec![];
        if apply {
            keep = vec![rollback.as_str(), "release:v1"];
            cmd.args(["--apply", "--keep", keep[0], "--keep", keep[1]]);
        }
        let serve = respond(&socket, |msg| {
            assert_eq!(msg, json!({"PruneImages":{"apply":apply, "keep":keep}}));
            json!([{"id":id, "allocated_bytes":8192}])
        });
        let (output, ()) = tokio::join!(cmd.output(), serve);
        let output = output.unwrap();
        assert!(output.status.success(), "{output:?}");
        let report = String::from_utf8(output.stdout).unwrap();
        assert!(report.contains(&id) && report.contains("8192 allocated bytes"));
        assert_eq!(report.contains("Dry run"), !apply);
        assert_eq!(report.contains("--keep"), !apply);
        assert_eq!(report.contains("Removed"), apply);
    }
}

#[tokio::test]
async fn doctor_checks_the_running_protocol_even_if_host_checks_fail() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = temp.path().join("roka-oci");
    fs::create_dir(&runtime).unwrap();
    let socket = UnixListener::bind(runtime.join("control.sock")).unwrap();
    std::os::unix::fs::symlink("/bin/sh", temp.path().join("skopeo")).unwrap();
    let damaged = "d".repeat(64);
    for (protocol, degraded) in [(3, false), (2, false), (3, true)] {
        let mut cmd = cli(temp.path());
        cmd.arg("doctor").env("PATH", temp.path());
        let serve = respond(&socket, |msg| {
            assert_eq!(msg, "RuntimeInfo");
            let mut info = json!({"backend": "roka-run", "version": "0.1.0", "protocol": protocol});
            if degraded {
                info["quarantined"] = json!([damaged]);
            }
            info
        });
        let (output, ()) = tokio::join!(cmd.output(), serve);
        let output = output.unwrap();
        let report = String::from_utf8(output.stdout).unwrap();
        // This disposable runtime has no anchor.
        assert!(!output.status.success());
        assert!(report.contains("Anchor"));
        assert_eq!(
            report.contains("/usr/bin/skopeo"),
            roka_oci::images::checked_skopeo().is_err()
        );
        if degraded {
            assert!(report.contains("FAIL  Supervisor"));
            assert!(report.contains("1 quarantined task"));
            assert!(report.contains(&damaged));
            assert!(report.contains("journalctl --user -u roka-runtime.service"));
        } else if protocol == 3 {
            assert!(report.contains("roka-run, protocol 3"));
            assert!(report.contains("ok    Supervisor"));
        } else {
            assert!(report.contains("Incompatible runtime"));
        }
    }
}

#[tokio::test]
async fn lost_launch_reply_never_replays_a_mutation() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = temp.path().join("roka-oci");
    fs::create_dir(&runtime).unwrap();
    let socket = UnixListener::bind(runtime.join("control.sock")).unwrap();
    let mut cmd = cli(temp.path());
    cmd.args(["run", "--rm", "demo"]);
    let disconnect = async {
        let (mut stream, _) = socket.accept().await.unwrap();
        let len = stream.read_u32().await.unwrap() as usize;
        let mut request = vec![0; len];
        stream.read_exact(&mut request).await.unwrap();
        let msg: Value = serde_json::from_slice(&request).unwrap();
        assert_eq!(msg["Launch"]["auto_remove"], true);
    };
    let (status, ()) = timeout(Duration::from_secs(10), async {
        tokio::join!(cmd.output(), disconnect)
    })
    .await
    .unwrap();
    let output = status.unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("Outcome unknown"));
}

#[tokio::test]
async fn exec_resolves_and_runs_in_one_request() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = temp.path().join("roka-oci");
    fs::create_dir(&runtime).unwrap();
    let socket = UnixListener::bind(runtime.join("control.sock")).unwrap();
    let mut cmd = cli(temp.path());
    cmd.args(["exec", "web", "/probe", "a b"]);
    let run = respond(&socket, |msg| {
        assert_eq!(msg, json!({"ExecContainer":["web",["/probe","a b"]]}));
        json!({"exit_code": 9, "stdout":"out", "stderr":"err"})
    });
    let (status, ()) = tokio::join!(cmd.output(), run);
    let output = status.unwrap();
    assert_eq!(output.status.code(), Some(9));
    assert_eq!(output.stdout, b"out");
    assert_eq!(output.stderr, b"err");
}

#[tokio::test]
async fn run_resolves_files_and_maps_service_options_before_launch() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = temp.path().join("roka-oci");
    fs::create_dir(&runtime).unwrap();
    let socket = UnixListener::bind(runtime.join("control.sock")).unwrap();
    fs::write(
        temp.path().join("config"),
        " # note\r\nK=old\r\n\nB=x=y z \n",
    )
    .unwrap();
    let mut cmd = cli(temp.path());
    cmd.current_dir(temp.path()).env("K", "new").args([
        "run",
        "-d",
        "--job",
        "--name",
        "web",
        "--env-file",
        "config",
        "-e",
        "K",
        "--network",
        "apps",
        "--hostname",
        "web-1.internal",
        "--network-alias",
        "api",
        "-v",
        "data:/db",
        "-v",
        "/srv/conf:/etc/app:ro",
        "--pids-limit",
        "64",
        "-w",
        "/db",
        "--entrypoint",
        "/bin/sh",
        "demo",
        "-c",
        "echo ok",
    ]);
    let serve = respond(&socket, |msg| {
        let s = &msg["Launch"]["service"];
        assert_eq!(s["job"], true);
        assert_eq!(s["env"], json!([["B", "x=y z "], ["K", "new"]]));
        assert_eq!(s["hostname"], "web-1.internal");
        assert_eq!(s["networks"][0]["aliases"], json!(["web", "api"]));
        assert_eq!(s["networks"][0]["name"], "apps");
        assert_eq!(s["networks"][0]["dns"], true);
        assert_eq!(s["volume_project"], "local");
        assert_eq!(s["mounts"][0]["Volume"]["source"], "local_data");
        assert_eq!(s["mounts"][1]["Bind"]["read_only"], true);
        assert_eq!(s["workdir"], "/db");
        assert_eq!(s["limits"]["pids"], "64");
        assert_eq!(s["program"]["entrypoint"], json!(["/bin/sh"]));
        assert_eq!(s["program"]["command"], json!(["-c", "echo ok"]));
        json!({"Started":"a".repeat(64)})
    });
    let (out, ()) = tokio::join!(cmd.output(), serve);
    assert!(out.unwrap().status.success());

    fs::write(temp.path().join("config"), "bad-secret-line").unwrap();
    let out = cmd.output().await.unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(err.contains("config:1") && !err.contains("bad-secret-line"));
}

#[tokio::test]
async fn image_commands_use_local_aliases_and_do_not_publish_partial_archives() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let runtime = home.join("roka-oci");
    fs::create_dir(&runtime).unwrap();
    let socket = UnixListener::bind(runtime.join("control.sock")).unwrap();
    let alias = "tag:docker.io/library/demo:latest";
    let mut cmd = cli(home);
    cmd.args(["push", "demo", "registry.example/app:v1"]);
    let (out, ()) = tokio::join!(
        cmd.output(),
        respond(&socket, |msg| {
            assert_eq!(msg, json!({"Push":[alias,"registry.example/app:v1"]}));
            json!("sha256:1234")
        })
    );
    assert_eq!(out.unwrap().stdout, b"sha256:1234\n");
    let mut cmd = cli(home);
    cmd.current_dir(home)
        .args(["save", "demo", "-o", "archive.tar"]);
    for n in [2, 3, 3] {
        let send = async {
            let (mut stream, msg) = request(&socket).await;
            assert_eq!(msg, json!({"Save":alias}));
            reply(&mut stream, json!({"Ok":3})).await;
            stream.write_all(&[0, 255, 1][..n]).await.unwrap();
        };
        let archive = home.join("archive.tar");
        let exists = archive.exists();
        let (out, ()) = tokio::join!(cmd.output(), send);
        let output = out.unwrap();
        assert_eq!(output.status.success(), !exists && n == 3, "{output:?}");
        if n < 3 {
            assert!(!archive.exists());
        } else {
            assert_eq!(fs::read(archive).unwrap(), [0, 255, 1]);
        }
    }
}

#[tokio::test]
async fn streaming_exec_sends_binary_data_and_logical_eof_before_receiving_status() {
    use std::process::Stdio;
    let temp = tempfile::tempdir().unwrap();
    let runtime = temp.path().join("roka-oci");
    fs::create_dir(&runtime).unwrap();
    let socket = UnixListener::bind(runtime.join("control.sock")).unwrap();
    let mut cmd = cli(temp.path());
    cmd.args(["exec", "-i", "web", "cat"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&[255, 0, 10])
        .await
        .unwrap();
    let serve = async {
        let (mut stream, msg) = request(&socket).await;
        assert_eq!(
            msg,
            json!({"ExecStream":{"key":"web","args":["cat"],"tty":null}})
        );
        let mut data = vec![];
        loop {
            let kind = stream.read_u8().await.unwrap();
            let len = stream.read_u32().await.unwrap();
            if kind == 4 {
                assert_eq!(len, 0);
                break;
            }
            assert_eq!(kind, 0);
            let mut input = vec![0; len as usize];
            stream.read_exact(&mut input).await.unwrap();
            data.extend(input);
        }
        assert_eq!(data, [255, 0, 10]);
        for (channel, bytes) in [(1, data), (2, vec![0, 254]), (3, vec![29])] {
            stream.write_u8(channel).await.unwrap();
            stream.write_u32(bytes.len() as u32).await.unwrap();
            stream.write_all(&bytes).await.unwrap();
        }
    };
    let (out, ()) = timeout(Duration::from_secs(10), async {
        tokio::join!(child.wait_with_output(), serve)
    })
    .await
    .unwrap();
    let out = out.unwrap();
    assert_eq!(out.status.code(), Some(29));
    assert_eq!(out.stdout, [255, 0, 10]);
    assert_eq!(out.stderr, [0, 254]);
}

#[path = "cli/compose.rs"]
mod compose;

#[tokio::test]
async fn build_accepts_local_named_contexts_and_inherited_arguments() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    fs::create_dir(home.join("project")).unwrap();
    fs::create_dir(home.join("assets")).unwrap();
    fs::write(home.join("assets/file"), "included").unwrap();
    fs::write(home.join("assets/hidden"), "excluded").unwrap();
    fs::write(home.join("assets/.dockerignore"), "hidden\n").unwrap();
    fs::write(
        home.join("project/Dockerfile"),
        "FROM assets\nARG BUILD_TEXT=default\nARG BUILD_MISSING=fallback\n\
         COPY --from=assets /file /$BUILD_TEXT/$BUILD_MISSING\n",
    )
    .unwrap();
    let output = cli(home)
        .current_dir(home)
        .env("BUILD_TEXT", "inherited")
        .env_remove("BUILD_MISSING")
        .args([
            "build",
            "project",
            "--oci",
            "layout",
            "--build-context",
            "assets=assets",
            "--build-arg",
            "BUILD_TEXT",
            "--build-arg",
            "BUILD_MISSING",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let blob = |digest: &str| {
        home.join("layout/blobs/sha256")
            .join(digest.strip_prefix("sha256:").unwrap())
    };
    let index: Value =
        serde_json::from_slice(&fs::read(home.join("layout/index.json")).unwrap()).unwrap();
    let manifest: Value = serde_json::from_slice(
        &fs::read(blob(index["manifests"][0]["digest"].as_str().unwrap())).unwrap(),
    )
    .unwrap();
    let mut paths = Vec::new();
    for layer in manifest["layers"].as_array().unwrap() {
        let reader =
            zstd::Decoder::new(fs::File::open(blob(layer["digest"].as_str().unwrap())).unwrap())
                .unwrap();
        let mut tar = tar::Archive::new(reader);
        for entry in tar.entries().unwrap() {
            paths.push(
                entry
                    .unwrap()
                    .path()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
            );
        }
    }
    assert!(paths.iter().any(|p| p == "file"));
    assert!(paths.iter().any(|p| p == "inherited/fallback"));
    assert!(!paths.iter().any(|p| p == "hidden"));
}

#[tokio::test]
async fn health_stats_and_events_resolve_once_and_use_the_exact_id() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = temp.path().join("roka-oci");
    fs::create_dir(&runtime).unwrap();
    let socket = UnixListener::bind(runtime.join("control.sock")).unwrap();
    let id = "a".repeat(64);
    let status = json!({
        "id": id, "state":"running", "health":"healthy", "exit_code":null,
        "restart_count":0, "started_at":10
    });
    let stats = json!({id.clone(): roka_oci::observe::ResourceStats {
        memory_bytes: Some(123), ..Default::default()
    }});
    let mut removed = status.clone();
    removed["state"] = json!("removed");
    let first = json!({"kind":"snapshot","status":status});
    let last = json!({"kind":"removed","status":removed});
    for (command, expected, lines) in [
        ("health", json!({"Health":id}), vec![&status]),
        ("stats", json!({"Stats":[id]}), vec![&stats]),
        ("events", json!({"Watch":id}), vec![&first, &last]),
    ] {
        let serve = async {
            respond(&socket, |req| {
                assert_eq!(req, json!({"ResolveTask":"demo"}));
                json!(id)
            })
            .await;
            let (mut connection, req) = request(&socket).await;
            assert_eq!(req, expected);
            for line in &lines {
                reply(&mut connection, json!({"Ok": line})).await;
            }
        };
        let mut run = cli(temp.path());
        run.args([command, "demo"]);
        let (output, ()) = tokio::join!(run.output(), serve);
        let output = output.unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let actual: Vec<Value> = String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(actual.iter().collect::<Vec<_>>(), lines);
    }
}

#[tokio::test]
async fn explicit_platform_replaces_wrong_architecture_tags_and_pins_the_result() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = temp.path().join("roka-oci");
    fs::create_dir(&runtime).unwrap();
    let socket = UnixListener::bind(runtime.join("control.sock")).unwrap();
    let tag = "tag:docker.io/library/demo:latest";
    let platform = roka_builder::Platform::host();
    let wanted = platform.to_string();
    let other = if platform.arch == "amd64" {
        "arm64"
    } else {
        "amd64"
    };
    let digest = format!("sha256:{}", "a".repeat(64));
    let id = "b".repeat(64);
    for cached in [false, true] {
        let mut cmd = cli(temp.path());
        cmd.args(["run", "-d", "--platform", &wanted, "demo"]);
        let serve = async {
            respond(&socket, |msg| {
                assert_eq!(msg, json!({"Image": tag}));
                json!({"Id":"a".repeat(64),"Architecture":if cached {platform.arch.as_str()} else {other}})
            }).await;
            if !cached {
                respond(&socket, |msg| {
                    assert_eq!(
                        msg,
                        json!({"Pull":["docker.io/library/demo:latest",wanted]})
                    );
                    json!(digest)
                })
                .await;
                respond(&socket, |msg| {
                    assert_eq!(msg, json!({"Tag":[digest, tag]}));
                    Value::Null
                })
                .await;
            }
            respond(&socket, |msg| {
                assert_eq!(msg["Launch"]["service"]["image"], digest);
                json!({"Started": id})
            })
            .await;
        };
        let (status, ()) = tokio::join!(cmd.output(), serve);
        assert_eq!(status.unwrap().stdout, format!("{id}\n").as_bytes());
    }
    let mut cmd = cli(temp.path());
    cmd.args(["run", "--platform", &wanted, &digest]);
    let mismatch = respond(&socket, |msg| {
        assert_eq!(msg, json!({"Image":digest}));
        json!({"Id":"a".repeat(64),"Architecture":other})
    });
    let (out, ()) = tokio::join!(cmd.output(), mismatch);
    assert!(String::from_utf8_lossy(&out.unwrap().stderr).contains("image ID does not match"));
}

fn import_transport(root: &Path) -> UnixListener {
    let docker = root.join("docker");
    fs::write(
        &docker,
        r#"#!/bin/sh
set -eu
cd "$(dirname "$0")"
test "$1 $2" = "--context orbstack"
shift 2
echo "$*" >> calls
case "$1 $2" in
    "context inspect") if test -f remote; then echo ssh://example; else echo unix:///tmp/test.sock; fi ;;
    "image save") cat archive.tar ;;
    "image inspect") printf 'sha256:%064d\n' 1 ;;
    "volume inspect") echo 'db created' ;;
    "ps --quiet") if test -f busy; then echo in-use; fi ;;
    "run --rm") echo test-volume ;;
    *) exit 1 ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&docker, fs::Permissions::from_mode(0o700)).unwrap();
    let runtime = root.join("roka-oci");
    fs::create_dir(&runtime).unwrap();
    UnixListener::bind(runtime.join("control.sock")).unwrap()
}

fn import_command(home: &Path, args: &[&str]) -> Command {
    let mut cmd = cli(home);
    cmd.env("PATH", format!("{}:/bin:/usr/bin", home.display()))
        .args(["import", "--context", "orbstack"])
        .args(args);
    cmd
}

#[tokio::test]
async fn docker_save_normalizes_only_referenced_files_and_uses_explicit_tag() {
    let root = tempfile::tempdir().unwrap();
    let socket = import_transport(root.path());
    let mut archive = tar::Builder::new(fs::File::create(root.path().join("archive.tar")).unwrap());
    let config = format!("blobs/sha256/{}", "a".repeat(64));
    let layer = format!("blobs/sha256/{}", "b".repeat(64));
    let manifest = serde_json::to_vec(&json!([{
        "Config": config, "RepoTags": ["x:old"], "Layers": [layer], "LayerSources": {}
    }]))
    .unwrap();
    for (path, data) in [
        ("index.json", b"{}".as_slice()),
        (layer.as_str(), b"layer"),
        (config.as_str(), b"config"),
        ("manifest.json", manifest.as_slice()),
    ] {
        let mut h = tar::Header::new_ustar();
        h.set_size(data.len() as u64);
        h.set_mode(0o644);
        archive.append_data(&mut h, path, data).unwrap();
    }
    archive.finish().unwrap();
    let mut cmd = import_command(root.path(), &["image", "x:old", "-t", "x:new"]);
    let check = async {
        use std::io::Read;
        let (mut stream, msg) = request(&socket).await;
        let input = Path::new(msg["Load"].as_str().unwrap());
        let mut output = tar::Archive::new(fs::File::open(input).unwrap());
        let files: Vec<_> = output
            .entries()
            .unwrap()
            .map(|entry| {
                let mut entry = entry.unwrap();
                let path = entry.path().unwrap().into_owned();
                let mut contents = String::new();
                entry.read_to_string(&mut contents).unwrap();
                (path, contents)
            })
            .collect();
        assert_eq!(files.len(), 3);
        assert_eq!(files[0].0, std::path::Path::new("manifest.json"));
        assert!(!files[0].1.contains("x:old"));
        assert_eq!(files[1], ("config.json".into(), "config".into()));
        assert_eq!(files[2], ("layers/0.tar".into(), "layer".into()));
        reply(&mut stream, json!({"Ok":"sha256:1234"})).await;
        respond(&socket, |msg| {
            assert_eq!(
                msg,
                json!({"Tag":["sha256:1234","tag:docker.io/library/x:new"]})
            );
            Value::Null
        })
        .await;
        input.to_owned()
    };
    let (result, input) = tokio::join!(cmd.output(), check);
    let result = result.unwrap();
    assert!(result.status.success(), "{result:?}");
    assert!(!input.exists());
    fs::write(root.path().join("archive.tar"), b"partial").unwrap();
    assert!(!cmd.output().await.unwrap().status.success());
    let calls = root.path().join("calls");
    fs::write(&calls, "").unwrap();
    fs::write(root.path().join("remote"), "").unwrap();
    let rejected = cmd.output().await.unwrap();
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("local Unix socket"));
    assert!(!fs::read_to_string(calls).unwrap().contains("image save"));
}

#[tokio::test]
async fn volume_import_requires_a_quiescent_source_and_pinned_read_only_helper() {
    let root = tempfile::tempdir().unwrap();
    let socket = import_transport(root.path());
    let args = [
        "volume",
        "db",
        "--as",
        "copy",
        "--helper-image",
        "busybox:local",
    ];
    let mut cmd = import_command(root.path(), &args);
    let check = async {
        let (mut stream, msg) = request(&socket).await;
        assert_eq!(msg, json!({"RestoreVolume":["local_copy",12]}));
        reply(&mut stream, json!({"Ok":null})).await;
        let mut bytes = [0; 12];
        stream.read_exact(&mut bytes).await.unwrap();
        assert_eq!(&bytes, b"test-volume\n");
        reply(&mut stream, json!({"Ok":null})).await;
    };
    let (result, ()) = tokio::join!(cmd.output(), check);
    let result = result.unwrap();
    assert!(result.status.success(), "{result:?}");
    let calls = root.path().join("calls");
    let log = fs::read_to_string(&calls).unwrap();
    assert_eq!(log.matches("ps --quiet --filter volume=db").count(), 2);
    assert!(log.contains("--pull=never --network=none --read-only"));
    assert!(log.contains("--mount type=volume,src=db,dst=/_data,readonly,volume-nocopy"));
    assert!(log.contains("--entrypoint=/bin/tar sha256:"));
    fs::write(&calls, "").unwrap();
    fs::write(root.path().join("busy"), "").unwrap();
    assert!(!cmd.output().await.unwrap().status.success());
    assert!(
        !import_command(
            root.path(),
            &["volume", "db,src=other", "--helper-image", "local"]
        )
        .output()
        .await
        .unwrap()
        .status
        .success()
    );
    assert!(!fs::read_to_string(&calls).unwrap().contains("run --rm"));
}
