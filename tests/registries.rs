//! Opt-in public pulls. Use a fresh store and an empty Docker config for each
//! provider so neither cached layers nor a developer's login can mask failures.
#![cfg(target_os = "linux")]

use std::{fs, process::Command};

use serde_json::Value;

fn check_registry(base: &str) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let project = root.join("project");
    fs::create_dir(&project).unwrap();
    fs::write(
        project.join("Dockerfile"),
        format!("FROM {base}\nCOPY --link marker /marker\n"),
    )
    .unwrap();
    fs::write(project.join("marker"), "registry test").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_roka"))
        .current_dir(root)
        .env("HOME", root)
        .env("DOCKER_CONFIG", root)
        .args([
            "build",
            "project",
            "--pull",
            "--platform",
            "linux/amd64",
            "--store",
            "store",
            "--oci",
            "layout",
            "--compression",
            "gzip",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{base}: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // The exporter already verifies each layer's digest and size during copy.
    let index: Value =
        serde_json::from_slice(&fs::read(root.join("layout/index.json")).unwrap()).unwrap();
    let read = |descriptor: &Value| -> Value {
        let digest = descriptor["digest"]
            .as_str()
            .unwrap()
            .strip_prefix("sha256:")
            .unwrap();
        let bytes = fs::read(root.join("layout/blobs/sha256").join(digest)).unwrap();
        assert_eq!(descriptor["size"], bytes.len());
        serde_json::from_slice(&bytes).unwrap()
    };
    let manifest = read(&index["manifests"][0]);
    let config = read(&manifest["config"]);
    let layers = manifest["layers"].as_array().unwrap();
    assert_eq!(config["architecture"], "amd64");
    assert!(layers.len() >= 2);
    assert_eq!(
        layers.len(),
        config["rootfs"]["diff_ids"].as_array().unwrap().len()
    );
    assert_eq!(
        layers.last().unwrap()["mediaType"],
        "application/vnd.oci.image.layer.v1.tar+gzip"
    );
}

#[test]
#[ignore = "pulls from Amazon ECR Public"]
fn ecr_public() {
    check_registry("public.ecr.aws/docker/library/hello-world:latest");
}

#[test]
#[ignore = "pulls from GitHub Container Registry"]
fn ghcr() {
    check_registry("ghcr.io/oras-project/oras:v1.2.2");
}

#[test]
#[ignore = "pulls from Docker Hub"]
fn docker_hub() {
    check_registry("docker.io/library/hello-world:latest");
}

#[test]
#[ignore = "pulls from gcr.io"]
fn gcr() {
    check_registry("gcr.io/distroless/static-debian12:nonroot");
}
