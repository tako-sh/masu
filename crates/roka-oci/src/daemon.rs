//! The runtime, its namespace owner and the reverse proxy have separate lifetimes.
//! Only the runtime holds image leases, controls the launcher and reconciles task bundles.
mod events;
mod monitor;
mod stats;
use crate::observe::{EventKind, Health, TaskState};

use crate::{
    data_dir,
    images::{self, Image},
    network::{NetworkManager, NetworkState, PublishedPort},
    protocol::{self, LaunchResult, Reply, Request, TaskSummary},
    run_dir,
    spec::{self, Spec, install},
    task::{Status, Task},
    valid_id, volume_root,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs,
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::AsyncReadExt,
    net::{UnixListener, UnixStream},
    sync::{Mutex as Gate, RwLock, watch},
};

type Result<T> = std::result::Result<T, String>;
fn error(e: io::Error) -> String {
    e.to_string()
}

#[derive(Default)]
struct Inventory {
    tasks: HashMap<String, Arc<Instance>>,
    names: HashMap<String, String>,
    published: HashMap<u16, (String, u16)>,
    // Do not recycle a task slot or collect any image while its ownership
    // is uncertain. Other verified tasks can still be inspected and stopped.
    quarantine: std::collections::HashSet<String>,
}

// Reserved names may outlive an instance during recovery or cleanup.
// An exact name that also prefixes a different ID remains ambiguous.
fn resolve_task<T>(
    tasks: &HashMap<String, T>,
    names: &HashMap<String, String>,
    key: &str,
) -> Result<String> {
    let mut found = names.get(key).filter(|id| tasks.contains_key(*id));
    if key.is_empty() {
        return Err("ambiguous container: ".to_owned());
    }
    if key.len() <= 64 && key.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        for id in tasks.keys().filter(|id| id.starts_with(key)) {
            if found.is_some_and(|name| name != id) {
                return Err(format!("ambiguous container: {key}"));
            }
            found = Some(id);
        }
    }
    found
        .cloned()
        .ok_or_else(|| format!("no such container: {key}"))
}

impl Inventory {
    fn image_pins(&self) -> Result<Vec<String>> {
        if !self.quarantine.is_empty() {
            return Err("Image collection suspended for unreconciled tasks".into());
        }
        Ok(self
            .tasks
            .values()
            .flat_map(|i| [i.image.id.clone(), i.record.spec.image.clone()])
            .collect())
    }

    fn register(&mut self, item: Arc<Instance>) {
        for port in &item.ports {
            if port.protocol.is_tcp() && port.peer_address.is_none() && port.host >= 1024 {
                self.published
                    .insert(port.host, (item.id.clone(), port.target));
            }
        }
        self.tasks.insert(item.id.clone(), item);
    }

    fn unpublish(&mut self, item: &Instance) {
        for port in &item.ports {
            if port.protocol.is_tcp()
                && self
                    .published
                    .get(&port.host)
                    .is_some_and(|(owner, _)| owner == &item.id)
            {
                self.published.remove(&port.host);
            }
        }
    }
}

struct Runtime {
    network: NetworkManager,
    images: Arc<images::TaskImages>,
    inventory: Mutex<Inventory>,
    // A mount is protected first by this gate and then by its inventory record.
    mounts: RwLock<()>,
}

#[derive(Clone, Copy)]
enum Removal {
    Force,
    Stopped,
    Unstarted,
}

impl Removal {
    fn check(self, status: &crate::task::Status, restarting: bool) -> Result<()> {
        if matches!(self, Self::Force) {
            return Ok(());
        }
        if status.running || restarting {
            return Err("stop the container before removing it".into());
        }
        if matches!(self, Self::Unstarted) && status.exit_code.is_some() {
            return Err("task has already started".into());
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
struct Record {
    spec: Spec,
    job: bool,
    image_id: String,
    #[serde(default)]
    auto_remove: bool,
}

fn task_state(status: &Status, restarting: bool) -> TaskState {
    if status.running {
        TaskState::Running
    } else if restarting {
        TaskState::Restarting
    } else if status.exit_code.is_some() {
        TaskState::Exited
    } else {
        TaskState::Created
    }
}

impl Record {
    fn summary(
        &self,
        id: &str,
        ports: &[PublishedPort],
        status: &Status,
        restarting: bool,
        all: bool,
    ) -> Option<TaskSummary> {
        if !all && !status.running {
            return None;
        }
        Some(TaskSummary {
            routing_labels: crate::domains::LABELS
                .iter()
                .filter_map(|&key| {
                    self.spec
                        .labels
                        .get(key)
                        .map(|v| (key.to_owned(), v.clone()))
                })
                .collect(),
            id: id.into(),
            name: self.spec.name.clone(),
            state: task_state(status, restarting).as_str().into(),
            image: self
                .spec
                .labels
                .get("sh.roka.image")
                .unwrap_or(&self.image_id)
                .clone(),
            ports: ports
                .iter()
                .filter(|p| p.protocol.is_tcp())
                .map(|port| (port.host, port.target))
                .collect(),
            udp_ports: ports
                .iter()
                .filter(|p| !p.protocol.is_tcp())
                .map(|port| (port.host, port.target))
                .collect(),
        })
    }
}

struct Instance {
    id: String,
    bundle: PathBuf,
    record: Record,
    image: Arc<Image>,
    ip: std::net::Ipv4Addr,
    network_namespace: PathBuf,
    ports: Vec<PublishedPort>,
    task: Task,
    control: Gate<()>,
    lifecycle: watch::Sender<u64>,
    monitor: Mutex<monitor::State>,
    events: tokio::sync::broadcast::Sender<crate::observe::Event>,
}

// The runtime is already inside the rootless network namespace. Use the
// exact task IP and port from the forwarding lease, never a caller's address.
async fn probe_published_port(
    ip: std::net::Ipv4Addr,
    ports: &[PublishedPort],
    host_port: u16,
) -> bool {
    let Some(port) = ports
        .iter()
        .find(|p| p.protocol.is_tcp() && p.host == host_port && host_port != 0)
    else {
        return false;
    };
    matches!(
        tokio::time::timeout(
            Duration::from_secs(2),
            tokio::net::TcpStream::connect((ip, port.target))
        )
        .await,
        Ok(Ok(_))
    )
}

impl Instance {
    pub(super) fn bump_lifecycle(&self) {
        self.lifecycle
            .send_modify(|version| *version = version.wrapping_add(1));
    }

    fn new(
        id: String,
        bundle: PathBuf,
        record: Record,
        image: Arc<Image>,
        network: &NetworkState,
    ) -> Result<Arc<Self>> {
        let mut task = Task::new(
            bundle.clone(),
            id.clone(),
            record.job,
            record.spec.options.get("log-opt").map(String::as_str),
        )?;
        if record
            .spec
            .options
            .get("log-driver")
            .is_some_and(|v| v == "none")
        {
            task = task.with_disabled_logs();
        }
        if let Some(signal) = record
            .spec
            .options
            .get("stop-signal")
            .map(String::as_str)
            .or_else(|| image.config["StopSignal"].as_str())
            .filter(|s| !s.is_empty())
        {
            task = task.with_stop_signal(signal)?;
        }
        let (lifecycle, _) = watch::channel(0);
        Ok(Arc::new(Self {
            id,
            bundle,
            record,
            image,
            ip: network.ip,
            network_namespace: network.namespace.clone(),
            ports: network.ports.clone(),
            task,
            control: Gate::new(()),
            lifecycle,
            monitor: Mutex::default(),
            events: tokio::sync::broadcast::channel(64).0,
        }))
    }

    fn inspect(&self) -> Value {
        let spec = &self.record.spec;
        let status = self.task.inspect();
        let backend = self.task.backend();
        let monitor = self.monitor.lock().unwrap();
        let state = task_state(&status, monitor.restarting);
        // Share endpoint names and aliases without the private gateway IDs.
        let networks = spec
            .network
            .networks
            .iter()
            .map(|network| (&network.name, &network.aliases))
            .collect::<std::collections::BTreeMap<_, _>>();
        let mounts=spec.mounts.iter().map(|m|json!({"kind":m.kind,"source":m.source,"target":m.target,"read_only":m.read_only})).collect::<Vec<_>>();
        json!({
            "id":self.id,"name":spec.name,"image":self.image.id,"labels":spec.labels,
            "pid":status.pid,"running":status.running,"started_at":status.started_at,
            "exit_code":status.exit_code.unwrap_or_default(),"state":state,
            "restart":spec.options.get("restart").map_or("no",String::as_str),"health":monitor.health.as_inspect_str(),"restart_count":monitor.restarts,
            "stop_timeout":spec.options.get("stop-timeout").and_then(|s|s.parse::<u64>().ok()).unwrap_or(10),
            "mounts":mounts,"ports":self.ports,"runtime":backend,
            "networks":networks, "auto_remove":self.record.auto_remove,
        })
    }

    async fn start(self: &Arc<Self>) -> Result<()> {
        let _control = self.control.lock().await;
        if !self.bundle.join("record.json").is_file() {
            return Err("Task is being removed".into());
        }
        self.start_monitored().await
    }

    async fn stop(&self, grace: u64) -> Result<()> {
        let _control = self.control.lock().await;
        let active = self.task.inspect().running || self.monitor.lock().unwrap().restarting;
        self.bump_lifecycle();
        self.cancel_monitor()?;
        if active {
            self.emit(EventKind::Stopping);
        }
        let result = self.task.stop(Duration::from_secs(grace)).await;
        if active && !self.task.inspect().running {
            self.emit(EventKind::Exited);
        }
        result
    }
}

fn private(path: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .map_err(error)?;
    let stat = path.symlink_metadata().map_err(error)?;
    if !stat.is_dir()
        || stat.uid() != rustix::process::geteuid().as_raw()
        || stat.mode() & 0o077 != 0
    {
        return Err(format!("Insecure runtime directory {}", path.display()));
    }
    Ok(())
}

fn save(bundle: &Path, record: &Record) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(bundle).map_err(error)?;
    file.write_all(&serde_json::to_vec(record).map_err(|_| "Invalid service record")?)
        .map_err(error)?;
    file.persist(bundle.join("record.json"))
        .map_err(|e| error(e.error))?;
    Ok(())
}

impl Runtime {
    fn find(&self, id: &str) -> Option<Arc<Instance>> {
        self.inventory.lock().unwrap().tasks.get(id).cloned()
    }

    fn task(&self, id: &str) -> Result<Arc<Instance>> {
        self.find(id).ok_or_else(|| "No such task".to_string())
    }

    fn resolve(&self, key: &str) -> Result<String> {
        let inv = self.inventory.lock().unwrap();
        resolve_task(&inv.tasks, &inv.names, key)
    }

    async fn exec(&self, id: &str, args: &[String], input: Vec<u8>) -> Reply {
        let result = self.task(id)?.task.exec_input(args, input).await?;
        Ok(json!({
            "exit_code": result.status.code().unwrap_or(-1),
            "stdout": String::from_utf8_lossy(&result.stdout),
            "stderr": String::from_utf8_lossy(&result.stderr),
        }))
    }

    fn snapshot(&self) -> Vec<Arc<Instance>> {
        self.inventory
            .lock()
            .unwrap()
            .tasks
            .values()
            .cloned()
            .collect()
    }

    async fn clean(&self, id: &str, bundle: &Path) -> Result<()> {
        // The task has stopped. Its network and writable layer are independent.
        // Join both before releasing the name, even if one teardown fails.
        let dir = bundle.to_owned();
        let (network, layer) = tokio::join!(
            self.network.remove(id),
            tokio::task::spawn_blocking(move || spec::cleanup(&dir))
        );
        network?;
        layer.map_err(|_| "OCI writable layer cleanup failed")??;
        // Never recurse into a live rootfs mount. Only tear down our own bundle.
        if bundle.join("rootfs").exists() {
            fs::remove_dir(bundle.join("rootfs")).map_err(error)?;
        }
        let logs = data_dir().join("logs").join(id);
        if let Err(e) = fs::remove_dir_all(logs)
            && e.kind() != io::ErrorKind::NotFound
        {
            return Err(error(e));
        }
        fs::remove_dir_all(bundle).map_err(error)
    }

    fn release_name(inv: &mut Inventory, name: &str, id: &str) {
        if inv.names.get(name).is_some_and(|owner| owner == id) {
            inv.names.remove(name);
        }
    }

    fn quarantine(&self, id: &str, bundle: &Path, name: Option<&str>) {
        let mut inv = self.inventory.lock().unwrap();
        let name = name
            .map(str::to_owned)
            .or_else(|| fs::read_to_string(bundle.join("name")).ok());
        if let Some(name) = name {
            inv.names.entry(name).or_insert_with(|| id.to_owned());
        }
        inv.quarantine.insert(id.to_owned());
    }

    async fn remove(&self, id: &str, removal: Removal) -> Result<()> {
        let Some(item) = self.find(id) else {
            return Ok(());
        };
        let _control = item.control.lock().await;
        if !self
            .find(id)
            .is_some_and(|current| Arc::ptr_eq(&current, &item))
        {
            return Ok(());
        }
        // Start, Stop and the restart monitor take the same gate. Check here
        // before invalidating any observer or changing the recorded intent.
        removal.check(
            &item.task.inspect(),
            item.monitor.lock().unwrap().restarting,
        )?;
        item.bump_lifecycle();
        item.cancel_monitor()?;
        match removal {
            Removal::Force => item.task.remove().await?,
            Removal::Stopped | Removal::Unstarted => item.task.remove_stopped().await?,
        }
        let record = item.bundle.join("record.json");
        if record.exists() {
            fs::remove_file(record).map_err(error)?;
        }
        item.emit(EventKind::Removed);
        self.inventory.lock().unwrap().unpublish(&item);
        if let Err(error) = self.clean(id, &item.bundle).await {
            self.quarantine(id, &item.bundle, Some(&item.record.spec.name));
            return Err(error);
        }
        let mut inv = self.inventory.lock().unwrap();
        inv.tasks.remove(id);
        Self::release_name(&mut inv, &item.record.spec.name, id);
        inv.quarantine.remove(id);
        Ok(())
    }

    async fn commit_install(&self, id: &str) -> Result<()> {
        let item = self.task(id)?;
        let _control = item.control.lock().await;
        let scope = item
            .record
            .spec
            .option("roka-install-cache")
            .ok_or("Not an installer")?;
        let status = item.task.inspect();
        if !item.record.job || status.running || status.exit_code != Some(0) {
            return Err("Installation did not finish successfully".into());
        }
        item.bump_lifecycle();
        item.cancel_monitor()?;
        item.task.remove().await?;
        // After this point recovery can discard the bundle, never restart it.
        // The normal Remove request still owns network, logs and name cleanup.
        fs::remove_file(item.bundle.join("record.json")).map_err(error)?;
        let _guard = self.mounts.read().await;
        let service = item.clone();
        let scope = scope.to_owned();
        tokio::task::spawn_blocking(move || {
            install::commit(&service.bundle, &service.id, &service.image.id, &scope)
        })
        .await
        .map_err(|_| "OCI installation failed")?
    }

    async fn gc_installs(&self, keys: Vec<String>) -> Result<tempfile::TempDir> {
        let _guard = self.mounts.write().await;
        let mut pins = install::Pins::default();
        pins.prepared.extend(keys);
        {
            let inventory = self.inventory.lock().unwrap();
            if !inventory.quarantine.is_empty() {
                return Err("Installation collection suspended for unreconciled tasks".into());
            }
            for item in inventory.tasks.values() {
                pins.pin(&item.id, &item.record.spec);
            }
        }
        tokio::task::spawn_blocking(move || pins.retire(&data_dir()))
            .await
            .map_err(|_| "OCI installation collection failed")?
    }

    // An installer can outlive a crashed proxy. Its usual deadline is ten
    // minutes. Bound each sweep and leave other one-shot commands alone.
    async fn reap_installers(&self) {
        let expired: Vec<_> = self
            .snapshot()
            .into_iter()
            .filter(|item| item.record.job && install::abandoned(&item.bundle, &item.record.spec))
            .take(4)
            .map(|item| item.id.clone())
            .collect();
        for id in expired {
            if let Err(e) = self.remove(&id, Removal::Force).await {
                tracing::warn!(%id,%e,"Could not remove abandoned installation job");
            }
        }
    }

    // The CLI acknowledges final output with RemoveStopped. If it disappears
    // before acknowledgement, wait for exit and give any reconnecting reader
    // a grace period. A normally removed task releases its timer immediately.
    fn arm_auto_remove(self: &Arc<Self>, item: &Arc<Instance>) {
        if !item.record.auto_remove {
            return;
        }
        let runtime = Arc::downgrade(self);
        let id = item.id.clone();
        let task = item.task.clone();
        let lifetime = item.lifecycle.subscribe();
        tokio::spawn(async move {
            let _ = task.wait().await;
            drop(task);
            if removal_due(lifetime, Duration::from_secs(60)).await
                && let Some(runtime) = runtime.upgrade()
                && let Err(error) = runtime.remove(&id, Removal::Stopped).await
            {
                tracing::warn!(%id, %error, "Could not collect auto-remove container");
            }
        });
    }

    async fn create(
        &self,
        service: crate::service::Service,
        auto_remove: bool,
    ) -> Result<Option<String>> {
        if auto_remove
            && (service.job || service.restart.is_some() || service.installation.is_some())
        {
            return Err("auto-remove requires a single run without a restart policy".into());
        }
        let job = service.job;
        let mut spec = spec::Spec::try_from(service)?;
        if spec.labels.get("sh.roka.managed").map(String::as_str) != Some("true") {
            return Err("Unmanaged container request".into());
        }
        let installer = spec.option("roka-install-cache").is_some();
        let mut _mount_guard = None;
        let Some(image) = self.images.lookup(&spec.image).await? else {
            return Ok(None);
        };
        // Only pin the selected object. Subsequent rebuilds can move a CLI
        // tag while this container is still running or being recovered.
        if spec.image.starts_with(crate::client::TAG_PREFIX) {
            spec.image.clone_from(&image.id);
        }
        let mut entropy = [0; 32];
        io::Read::read_exact(
            &mut fs::File::open("/dev/urandom").map_err(error)?,
            &mut entropy,
        )
        .map_err(error)?;
        let id = hex::encode(entropy);
        let name = spec.name.clone();
        let bundle = run_dir().join("tasks").join(&id);
        {
            let mut inv = self.inventory.lock().unwrap();
            if inv.names.contains_key(&name) {
                return Err("Container name already in use".into());
            }
            fs::DirBuilder::new()
                .mode(0o700)
                .create(&bundle)
                .map_err(error)?;
            inv.names.insert(name.clone(), id.clone());
        }
        let result = async {
            // Store the reservation independently of the record. Even a
            // damaged record cannot make a live worker name available again.
            fs::write(bundle.join("name"), &name).map_err(error)?;
            if installer
                || spec.option("roka-prepared").is_some()
                || spec.mounts.iter().any(|mount| mount.kind == "volume")
            {
                _mount_guard = Some(self.mounts.read().await);
            }
            // Prepare mounts alongside the network. Always join both operations
            // before rollback so a late mount cannot outlive its task directory.
            let network_spec = spec.network.clone();
            let path = bundle.clone();
            let task_id = id.clone();
            let (network, layer) = tokio::join!(
                self.network.setup(&id, &network_spec),
                tokio::task::spawn_blocking(move || {
                    spec::prepare_root(&spec, &task_id, &path, &image, auto_remove)?;
                    Ok::<_, String>((spec, image))
                })
            );
            let network = network?;
            let (spec, image) = layer.map_err(|_| "OCI mount preparation failed")??;
            let record = Record {
                spec,
                job,
                image_id: image.id.clone(),
                auto_remove,
            };
            let item = Instance::new(id.clone(), bundle.clone(), record, image, &network)?;
            let service = item.clone();
            tokio::task::spawn_blocking(move || {
                spec::write_plan(
                    &service.record.spec,
                    &service.id,
                    &service.bundle,
                    &service.image,
                    &network,
                )?;
                save(&service.bundle, &service.record)
            })
            .await
            .map_err(|_| "OCI preparation failed")??;
            self.inventory.lock().unwrap().register(item);
            Ok(id.clone())
        }
        .await;
        if result.is_err() {
            match self.clean(&id, &bundle).await {
                Ok(()) => {
                    let mut inv = self.inventory.lock().unwrap();
                    Self::release_name(&mut inv, &name, &id);
                }
                Err(e) => {
                    tracing::error!(%id,%e,"Incomplete OCI rollback");
                    self.quarantine(&id, &bundle, Some(&name));
                }
            }
        }
        result.map(Some)
    }

    async fn launch(
        self: &Arc<Self>,
        service: crate::service::Service,
        auto_remove: bool,
    ) -> Result<LaunchResult> {
        let Some(id) = self.create(service, auto_remove).await? else {
            return Ok(LaunchResult::MissingTag);
        };
        let task = self.task(&id)?;
        let started = task.start().await;
        self.arm_auto_remove(&task);
        if let Err(e) = started {
            // Preserve evidence when launch may already have succeeded.
            let _ = self.remove(&id, Removal::Unstarted).await;
            return Err(format!("starting {} ({id}): {e}", task.record.spec.name));
        }
        Ok(LaunchResult::Started(id))
    }

    async fn recover_task(self: &Arc<Self>, id: &str, bundle: &Path) -> Result<()> {
        private(bundle)?;
        let bytes = match fs::read(bundle.join("record.json")) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if bundle.join("states").join(id).try_exists().map_err(error)?
                    || bundle.join("pid").try_exists().map_err(error)?
                {
                    return Err("Task state without an ownership record".into());
                }
                return self.clean(id, bundle).await;
            }
            Err(e) => return Err(error(e)),
        };
        let record: Record = serde_json::from_slice(&bytes).map_err(|_| "Invalid task record")?;
        {
            let mut inv = self.inventory.lock().unwrap();
            if inv.names.contains_key(&record.spec.name) {
                return Err("Duplicate task name".into());
            }
            inv.names.insert(record.spec.name.clone(), id.to_owned());
        }
        let image = self.images.resolve(&record.image_id).await?;
        let network = self.network.restore(id).await?;
        let item = Instance::new(id.to_owned(), bundle.to_owned(), record, image, &network)?;
        let status = item.task.adopt().await?;
        item.recover_monitor(&status)?;

        self.inventory.lock().unwrap().register(item.clone());
        self.arm_auto_remove(&item);
        Ok(())
    }

    async fn recover(self: &Arc<Self>) -> Result<()> {
        let tasks = run_dir().join("tasks");
        for entry in fs::read_dir(&tasks).map_err(error)? {
            let dir = entry.map_err(error)?;
            let Some(id) = dir.file_name().into_string().ok().filter(|s| valid_id(s)) else {
                tracing::error!("Unexpected entry in runtime task directory");
                continue;
            };
            if !dir.file_type().map_err(error)?.is_dir() {
                continue;
            }
            let bundle = dir.path();
            if let Err(err) = self.recover_task(&id, &bundle).await {
                tracing::error!(%id,%err,"Quarantined task. Inspect its state before retrying recovery");
                self.quarantine(&id, &bundle, None);
            }
        }
        // XDG_RUNTIME_DIR disappears on host reboot. Never sweep persistent volumes.
        for kind in ["writable", "logs"] {
            for dir in fs::read_dir(data_dir().join(kind)).map_err(error)? {
                let dir = dir.map_err(error)?;
                let name = dir.file_name();
                if name.to_str().is_some_and(|id| {
                    valid_id(id) || kind == "writable" && id.starts_with(".retired-")
                }) && !tasks.join(name).try_exists().map_err(error)?
                    && let Err(e) = fs::remove_dir_all(dir.path())
                {
                    tracing::warn!(%e,"Could not reclaim stale task directory");
                }
            }
        }
        Ok(())
    }

    async fn handle(self: &Arc<Self>, request: Request) -> Reply {
        {
            let inventory = self.inventory.lock().unwrap();
            match &request {
                Request::Inspect(id)
                | Request::Health(id)
                | Request::ProbeHttp { id, .. }
                | Request::ProbeTcp { id, .. }
                | Request::Remove(id)
                | Request::RemoveStopped(id)
                | Request::Stop(id, _)
                    if inventory.quarantine.contains(id) =>
                {
                    return Err("Task recovery incomplete".into());
                }
                _ => (),
            }
        }
        match request {
            Request::CheckRuntimeWithTcp => {
                return Ok(Value::String("roka-run".into()));
            }
            Request::RuntimeInfo => {
                let mut quarantined: Vec<_> = self
                    .inventory
                    .lock()
                    .unwrap()
                    .quarantine
                    .iter()
                    .cloned()
                    .collect();
                quarantined.sort_unstable();
                return Ok(json!(protocol::RuntimeInfo {
                    backend: "roka-run".into(),
                    version: env!("CARGO_PKG_VERSION").into(),
                    protocol: protocol::VERSION,
                    quarantined,
                }));
            }
            Request::Launch { protocol, .. } | Request::Create { protocol, .. }
                if protocol != protocol::VERSION =>
            {
                return Err(format!(
                    "Incompatible launch protocol {protocol}, expected {}. Upgrade the client and runtime together and restart the Roka services",
                    protocol::VERSION
                ));
            }
            Request::Launch {
                service,
                auto_remove,
                ..
            } => {
                return Ok(json!(self.launch(*service, auto_remove).await?));
            }
            Request::Create { service, .. } => {
                return self
                    .create(*service, false)
                    .await?
                    .map(Value::String)
                    .ok_or_else(|| "image not found".into());
            }
            Request::Start(id) => {
                let item = self.task(&id)?;
                // An acknowledgement or timer for this ID must never apply
                // to a different execution. Auto-remove IDs are single use.
                if item.record.auto_remove {
                    return Err("cannot restart an auto-remove container".into());
                }
                item.start().await?;
            }
            Request::Wait(id) => return self.task(&id)?.task.wait().await.map(Value::from),
            Request::Terminate(id) => self.task(&id)?.task.terminate()?,
            Request::Stop(id, grace) => {
                if let Some(item) = self.find(&id) {
                    item.stop(grace).await?
                }
            }
            Request::Remove(id) => self.remove(&id, Removal::Force).await?,
            Request::RemoveStopped(id) => self.remove(&id, Removal::Stopped).await?,
            Request::Inspect(id) => {
                return Ok(self.find(&id).map_or(Value::Null, |item| item.inspect()));
            }
            Request::Watch(_) => unreachable!("watch is streamed"),
            Request::Health(id) => {
                let item = self.task(&id)?;
                let _guard = item.control.lock().await;
                if !self
                    .find(&id)
                    .is_some_and(|current| Arc::ptr_eq(&current, &item))
                {
                    return Err("task removed".into());
                }
                return Ok(json!(item.status()));
            }
            Request::Stats(ids) => return self.stats(ids).await,
            Request::ProbeHttp {
                id,
                host_port,
                probe,
            } => {
                let item = self.task(&id)?;
                // Pin the task and its forwarding lease through the whole bounded
                // request. Never send private headers to a recycled address.
                let _guard = item.control.lock().await;
                if !self
                    .find(&id)
                    .is_some_and(|current| Arc::ptr_eq(&item, &current))
                {
                    return Ok(Value::Bool(false));
                }
                let Some(port) = item
                    .ports
                    .iter()
                    .find(|p| p.protocol.is_tcp() && p.host == host_port && host_port != 0)
                else {
                    return Ok(Value::Bool(false));
                };
                let before = item.status();
                if !before.ready() {
                    return Ok(Value::Bool(false));
                }
                let ok = probe.check(item.ip, port.target).await?;
                let after = item.status();
                return Ok(Value::Bool(
                    ok && after.ready() && before.same_process(&after),
                ));
            }
            Request::ProbeTcp { id, host_port } => {
                let item = self.task(&id)?;
                let (ip, ports, pid, mut lifecycle) = {
                    let _control = item.control.lock().await;
                    if !self
                        .find(&id)
                        .is_some_and(|current| Arc::ptr_eq(&current, &item))
                    {
                        return Ok(Value::Bool(false));
                    }
                    let status = item.task.inspect();
                    if !item.status().ready() || !status.running {
                        return Ok(Value::Bool(false));
                    }
                    (
                        item.ip,
                        item.ports.clone(),
                        status.pid,
                        item.lifecycle.subscribe(),
                    )
                };
                let version = *lifecycle.borrow();
                let ready = tokio::select! {
                    ready = probe_published_port(ip, &ports, host_port) => ready,
                    _ = lifecycle.changed() => false,
                };
                if !ready {
                    return Ok(Value::Bool(false));
                }
                let _control = item.control.lock().await;
                let current = self
                    .find(&id)
                    .is_some_and(|current| Arc::ptr_eq(&current, &item));
                let status = item.task.inspect();
                return Ok(Value::Bool(
                    current
                        && *lifecycle.borrow() == version
                        && status.running
                        && status.pid == pid
                        && item.status().ready(),
                ));
            }
            Request::MachineState => {
                let inv = self.inventory.lock().unwrap();
                return Ok(json!((
                    inv.tasks.len()
                        + inv
                            .quarantine
                            .iter()
                            .filter(|id| !inv.tasks.contains_key(*id))
                            .count(),
                    inv.published.keys().collect::<Vec<_>>()
                )));
            }
            Request::ResolveTask(key) => return self.resolve(&key).map(Value::String),
            Request::Ps { all } => {
                // Stay in memory. Full inspect also checks each task's on-disk
                // bundle and serializes its mounts, health and arbitrary labels.
                let rows = self
                    .snapshot()
                    .iter()
                    .filter_map(|item| {
                        let status = item.task.inspect();
                        let restarting =
                            all && !status.running && item.monitor.lock().unwrap().restarting;
                        item.record
                            .summary(&item.id, &item.ports, &status, restarting, all)
                    })
                    .map(|row| json!(row))
                    .collect();
                return Ok(Value::Array(rows));
            }
            Request::List(labels) => {
                return Ok(Value::Array(
                    self.snapshot()
                        .iter()
                        .filter(|item| {
                            labels.iter().all(|label| {
                                label.split_once('=').is_some_and(|(key, value)| {
                                    item.record.spec.labels.get(key).is_some_and(|v| v == value)
                                })
                            })
                        })
                        .map(|item| item.inspect())
                        .collect(),
                ));
            }
            Request::Prestage(path, pin, cwd, clean) => {
                return images::prestage(path, pin, cwd, clean)
                    .await
                    .map(|_| Value::Null);
            }
            Request::ReuseImage(id, tag) => return images::reuse(id, tag).await.map(Value::Bool),
            Request::ImportLayout(path, manifest, id) => {
                return images::import_layout(path, manifest, id)
                    .await
                    .map(Value::String);
            }
            Request::Import(path, id) => {
                return images::import_archive(&path, &id).await.map(Value::String);
            }
            Request::Pull(reference, platform) => {
                return images::pull(&reference, platform.as_deref())
                    .await
                    .map(Value::String);
            }
            Request::Tag(source, alias) => images::tag(&source, &alias).await?,
            Request::Volumes => {
                let names = tokio::task::spawn_blocking(|| spec::volumes::list(&volume_root()))
                    .await
                    .map_err(|e| e.to_string())??;
                return Ok(json!(names));
            }
            Request::RemoveVolume(name) => self.remove_volume(&name).await?,
            Request::Images => return images::list().await.map(|rows| json!(rows)),
            Request::Push(reference, destination) => {
                return images::push(&reference, &destination)
                    .await
                    .map(Value::String);
            }
            Request::Load(path) => return images::load_archive(&path).await.map(Value::String),
            Request::Image(reference) => return images::inspect(&reference).await,
            Request::Evict(reference) => images::remove(&reference, &self.pins()?).await?,
            Request::Gc(mut pins) => {
                pins.extend(self.pins()?);
                images::gc(&pins).await?
            }
            Request::PruneImages { keep, apply } => {
                return images::prune(self.pins()?, keep, apply)
                    .await
                    .map(|images| json!(images));
            }
            Request::CommitInstall(id) => self.commit_install(&id).await?,
            Request::HasInstall { key, image, scope } => {
                let image = self.images.resolve(&image).await?;
                let _guard = self.mounts.read().await;
                return install::present(&data_dir(), &key, &image.id, &scope).map(Value::Bool);
            }
            Request::Exec(id, args, input) => return self.exec(&id, &args, input).await,
            Request::ExecContainer(key, args) => {
                return self.exec(&self.resolve(&key)?, &args, Vec::new()).await;
            }
            Request::ExecStream { .. }
            | Request::Assets(..)
            | Request::BackupVolume(_)
            | Request::RestoreVolume(..)
            | Request::Save(_)
            | Request::GcInstalls(_)
            | Request::ForwardPort(_) => {
                unreachable!()
            }
        }
        Ok(Value::Null)
    }

    fn check_unused(&self, name: &str) -> Result<()> {
        let inv = self.inventory.lock().unwrap();
        if !inv.quarantine.is_empty() {
            return Err("Volume operation suspended for unreconciled tasks".into());
        }
        for item in inv.tasks.values() {
            let spec = &item.record.spec;
            if spec
                .mounts
                .iter()
                .any(|m| m.kind == "volume" && m.source == name)
            {
                return Err(format!("Volume is in use by {}", spec.name));
            }
        }
        Ok(())
    }

    async fn backup_volume(&self, name: String) -> Result<fs::File> {
        let _guard = self.mounts.write().await;
        self.check_unused(&name)?;
        tokio::task::spawn_blocking(move || spec::volumes::backup(&volume_root(), &name))
            .await
            .map_err(|e| e.to_string())?
    }

    async fn restore_volume(&self, name: String, size: u64, stream: &mut UnixStream) -> Result<()> {
        use tokio::io::AsyncWriteExt;
        let mut file =
            tokio::fs::File::from_std(tempfile::tempfile_in(volume_root()).map_err(error)?);
        protocol::send(stream, &Reply::Ok(Value::Null))
            .await
            .map_err(error)?;
        if tokio::io::copy(&mut stream.take(size), &mut file)
            .await
            .map_err(error)?
            != size
        {
            return Err("Truncated volume archive".into());
        }
        file.flush().await.map_err(error)?;
        let file = file.into_std().await;
        // No mount lock while receiving bytes. Atomic no-replace publication
        // also prevents races with first use of a brand new volume.
        self.check_unused(&name)?;
        tokio::task::spawn_blocking(move || spec::volumes::restore(&volume_root(), &name, file))
            .await
            .map_err(|e| e.to_string())?
    }

    async fn remove_volume(&self, name: &str) -> Result<()> {
        let trash = {
            let _guard = self.mounts.write().await;
            self.check_unused(name)?;
            spec::volumes::retire(&volume_root(), name)?
        };
        tokio::task::spawn_blocking(move || trash.close())
            .await
            .map_err(|e| e.to_string())?
            .map_err(error)
    }

    fn pins(&self) -> Result<Vec<String>> {
        self.inventory.lock().unwrap().image_pins()
    }

    // The VM guest can only target a loopback port published by a live task.
    // Resolve targets in the owner namespace, bypassing a second TCP proxy.
    async fn forward(&self, stream: &mut UnixStream, port: u16) -> io::Result<()> {
        let published = || {
            let inventory = self.inventory.lock().unwrap();
            let (id, target) = inventory.published.get(&port)?;
            Some((inventory.tasks.get(id)?.clone(), *target))
        };
        let unavailable = Reply::Err("port is not published".into());
        let Some((item, target)) = published() else {
            return protocol::send(stream, &unavailable).await;
        };
        let mut lifecycle = {
            let _guard = item.control.lock().await;
            if !item.task.inspect().running
                || !published().is_some_and(|(current, _)| Arc::ptr_eq(&current, &item))
            {
                return protocol::send(stream, &unavailable).await;
            }
            item.lifecycle.subscribe()
        };
        tokio::select! {
            biased;
            _ = lifecycle.changed() => Ok(()),
            result = async {
                let Ok(Ok(mut upstream)) = tokio::time::timeout(
                    Duration::from_secs(5), tokio::net::TcpStream::connect((item.ip,target))
                ).await else {
                    return protocol::send(stream,&unavailable).await;
                };
                upstream.set_nodelay(true)?;
                protocol::send(stream,&Reply::Ok(Value::Null)).await?;
                tokio::io::copy_bidirectional_with_sizes(
                    stream,
                    &mut upstream,
                    256 * 1024,
                    256 * 1024,
                )
                .await?;
                Ok(())
            } => result
        }
    }

    // The guest bridge accepted a vsock connection for a published port and
    // handed the supervisor its descriptor. Relay directly between it and the
    // container's TCP endpoint without an intermediate copy.
    async fn forward_socket(self: &Arc<Self>, mut control: UnixStream) -> io::Result<()> {
        use std::os::fd::{FromRawFd, IntoRawFd};
        protocol::check_peer(&control)?;
        let (port, descriptor) = protocol::receive_forward(&mut control).await?;
        // SAFETY: the received descriptor is a unique stream socket here.
        let raw = unsafe { std::os::unix::net::UnixStream::from_raw_fd(descriptor.into_raw_fd()) };
        raw.set_nonblocking(true)?;
        let mut vsock = UnixStream::from_std(raw)?;
        let published = || {
            let inventory = self.inventory.lock().unwrap();
            let (id, target) = inventory.published.get(&port)?;
            Some((inventory.tasks.get(id)?.clone(), *target))
        };
        let Some((item, target)) = published() else {
            return Ok(());
        };
        let mut lifecycle = {
            let _guard = item.control.lock().await;
            if !item.task.inspect().running
                || !published().is_some_and(|(current, _)| Arc::ptr_eq(&current, &item))
            {
                return Ok(());
            }
            item.lifecycle.subscribe()
        };
        tokio::select! {
            biased;
            _ = lifecycle.changed() => Ok(()),
            result = async {
                let Ok(Ok(mut upstream)) = tokio::time::timeout(
                    Duration::from_secs(5),
                    tokio::net::TcpStream::connect((item.ip, target)),
                ).await else {
                    return Ok(());
                };
                upstream.set_nodelay(true)?;
                tokio::io::copy_bidirectional_with_sizes(
                    &mut vsock,
                    &mut upstream,
                    256 * 1024,
                    256 * 1024,
                ).await?;
                Ok(())
            } => result,
        }
    }

    async fn connection(self: &Arc<Self>, mut stream: UnixStream) -> io::Result<()> {
        protocol::check_peer(&stream)?;
        let request = tokio::time::timeout(
            Duration::from_secs(10),
            protocol::receive::<Request>(&mut stream),
        )
        .await??;
        if let Request::ExecStream { key, args, tty } = request {
            return match self.resolve(&key).and_then(|id| self.task(&id)) {
                Ok(item) => item.task.exec_stream(&args, tty, stream).await,
                Err(message) => {
                    protocol::write_frame(&mut stream, protocol::ERROR, message.as_bytes()).await
                }
            };
        }
        if let Request::Watch(id) = request {
            return self.stream_events(id, stream).await;
        }
        if let Request::ForwardPort(port) = request {
            return self.forward(&mut stream, port).await;
        }
        if let Request::GcInstalls(pins) = request {
            let trash = match self.gc_installs(pins).await {
                Ok(trash) => trash,
                Err(e) => return protocol::send(&mut stream, &Reply::Err(e)).await,
            };
            // The proxy holds its publication lock until the reply. Unlink
            // retired contents after releasing it, even if the proxy exits.
            let sent = protocol::send(&mut stream, &Reply::Ok(Value::Null)).await;
            if let Err(e) = tokio::task::spawn_blocking(move || trash.close()).await? {
                tracing::warn!(%e, "Could not reclaim retired installation files");
            }
            self.reap_installers().await;
            return sent;
        }
        if let Request::RestoreVolume(name, size) = request {
            let result = self
                .restore_volume(name, size, &mut stream)
                .await
                .map(|_| Value::Null);
            return protocol::send(&mut stream, &result).await;
        }
        let download = match &request {
            Request::BackupVolume(name) => Some(self.backup_volume(name.clone()).await),
            Request::Assets(reference, source) => {
                Some(images::copy_assets(reference, source).await)
            }
            Request::Save(reference) => Some(images::save(reference).await),
            _ => None,
        };
        if let Some(result) = download {
            match result {
                Ok(file) => {
                    protocol::send(&mut stream, &Reply::Ok(json!(file.metadata()?.len()))).await?;
                    tokio::io::copy(&mut tokio::fs::File::from_std(file), &mut stream).await?;
                }
                Err(e) => protocol::send(&mut stream, &Reply::Err(e)).await?,
            }
            return Ok(());
        }
        // Drop abandoned observers promptly. Mutations run to completion even
        // if the proxy is upgraded while writing the reply.
        let response = if matches!(
            request,
            Request::Wait(_) | Request::ProbeHttp { .. } | Request::Health(_)
        ) {
            tokio::select! {response=self.handle(request)=>response,_=stream.read_u8()=>return Ok(())}
        } else {
            self.handle(request).await
        };
        protocol::send(&mut stream, &response).await
    }
}

async fn removal_due(mut lifetime: watch::Receiver<u64>, grace: Duration) -> bool {
    // Stop and restart notifications are not acknowledgements. Only dropping
    // the instance (and therefore the sender) cancels deferred collection.
    let removed = async { while lifetime.changed().await.is_ok() {} };
    tokio::time::timeout(grace, removed).await.is_err()
}

pub async fn serve() -> Result<()> {
    let root = run_dir();
    let mapping = fs::read_to_string("/proc/self/uid_map").map_err(error)?;
    let mut fields = mapping.split_whitespace();
    if !rustix::process::geteuid().is_root()
        || fields.next() != Some("0")
        || fields.next().is_none_or(|s| s == "0")
        || fields.next() != Some("1")
    {
        return Err("Runtime requires a mapped rootless user namespace".into());
    }
    private(&root)?;
    let lock = fs::File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join("control.lock"))
        .map_err(error)?;
    lock.try_lock().map_err(|_| "Runtime is already running")?;
    for path in [
        root.join("tasks"),
        data_dir(),
        volume_root(),
        data_dir().join("writable"),
        data_dir().join("prepared"),
        data_dir().join("install-cache"),
        data_dir().join("logs"),
    ] {
        private(&path)?
    }
    crate::task::preflight().await?;
    let runtime = Arc::new(Runtime {
        network: NetworkManager::new(root.clone())?,
        images: Arc::default(),
        inventory: Mutex::default(),
        mounts: RwLock::new(()),
    });
    runtime.recover().await?;
    let path = root.join("control.sock");
    if path.exists() {
        fs::remove_file(&path).map_err(error)?;
    }
    let listener = UnixListener::bind(&path).map_err(error)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).map_err(error)?;
    let forward_path = root.join("forward.sock");
    if forward_path.exists() {
        fs::remove_file(&forward_path).map_err(error)?;
    }
    let forwards = UnixListener::bind(&forward_path).map_err(error)?;
    fs::set_permissions(&forward_path, fs::Permissions::from_mode(0o600)).map_err(error)?;
    crate::supervision::notify("READY=1").map_err(error)?;
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (stream, _) = accepted.map_err(error)?;
                let runtime = runtime.clone();
                tokio::spawn(async move {
                    let _ = runtime.connection(stream).await;
                });
            }
            accepted = forwards.accept() => {
                let (stream, _) = accepted.map_err(error)?;
                let runtime = runtime.clone();
                tokio::spawn(async move {
                    let _ = runtime.forward_socket(stream).await;
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;
    use tokio::net::{TcpListener, TcpStream};

    #[test]
    fn quarantined_tasks_block_image_collection() {
        let mut inventory = Inventory::default();
        assert!(inventory.image_pins().unwrap().is_empty());
        inventory.quarantine.insert("uncertain".into());
        assert!(inventory.image_pins().unwrap_err().contains("suspended"));
    }

    #[test]
    fn ps_filters_before_copying_labels_and_ports() {
        let mut record = Record {
            spec: Spec::default(),
            job: false,
            auto_remove: false,
            image_id: "sha256:fixture".into(),
        };
        record.spec.name = "web".into();
        record
            .spec
            .labels
            .insert("sh.roka.image".into(), "demo".into());
        record
            .spec
            .labels
            .insert("unrelated".into(), "x".repeat(8192));
        let ports = [PublishedPort {
            protocol: Default::default(),
            host: 8080,
            target: 80,
            peer_address: None,
        }];
        let stopped = Status {
            exit_code: Some(0),
            ..Status::default()
        };
        let running = Status {
            running: true,
            ..Status::default()
        };
        let id = "a".repeat(64);
        let rows = std::iter::repeat_n(&stopped, 10_000)
            .chain([&running])
            .filter_map(|status| record.summary(&id, &ports, status, false, false))
            .collect::<Vec<_>>();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].image, "demo");
        assert_eq!(rows[0].ports, [(8080, 80)]);
        let bytes = serde_json::to_vec(&Reply::Ok(json!(rows))).unwrap();
        assert!(bytes.len() < 256, "{} bytes", bytes.len());
        record.spec.labels.clear();
        let full = record.summary(&id, &ports, &stopped, false, true).unwrap();
        assert_eq!(full.image, record.image_id);
        assert_eq!(full.state, "exited");
        assert_eq!(task_state(&stopped, true), TaskState::Restarting);
    }

    #[test]
    fn auto_remove_intent_survives_recovery_and_defaults_off_for_old_records() {
        let dir = tempfile::tempdir().unwrap();
        let mut record = json!({"spec": Spec::default(), "image_id": "image", "job": false});
        let mut old: Record = serde_json::from_value(record.take()).unwrap();
        assert!(!old.auto_remove);
        old.auto_remove = true;
        save(dir.path(), &old).unwrap();
        let bytes = fs::read(dir.path().join("record.json")).unwrap();
        assert!(
            serde_json::from_slice::<Record>(&bytes)
                .unwrap()
                .auto_remove
        );
    }

    #[tokio::test]
    async fn cleanup_waits_for_output_ack_or_collects_after_grace() {
        let (sender, lifetime) = watch::channel(0);
        sender.send_replace(1);
        // A stop notification must not cancel collection after the CLI dies.
        assert!(removal_due(lifetime.clone(), Duration::ZERO).await);
        let ack = async {
            tokio::task::yield_now().await;
            drop(sender);
        };
        let (due, ()) = tokio::join!(removal_due(lifetime, Duration::from_secs(5)), ack);
        assert!(!due);
    }

    #[test]
    fn stale_removal_cannot_stop_a_new_run_or_cancel_a_pending_restart() {
        let mut status = crate::task::Status::default();
        Removal::Unstarted.check(&status, false).unwrap();
        status.exit_code = Some(0);
        Removal::Stopped.check(&status, false).unwrap();
        assert!(Removal::Unstarted.check(&status, false).is_err());
        assert!(Removal::Stopped.check(&status, true).is_err());
        status.exit_code = None;
        status.running = true;
        assert!(Removal::Stopped.check(&status, false).is_err());
        assert!(Removal::Unstarted.check(&status, false).is_err());
        Removal::Force.check(&status, false).unwrap();
    }

    #[test]
    fn names_and_short_ids_must_resolve_unambiguously() {
        let tasks = HashMap::from([("123ab".into(), ()), ("123cd".into(), ())]);
        let names = HashMap::from([
            ("web".into(), "123ab".into()),
            ("worker".into(), "123cd".into()),
            ("reserved".into(), "99999".into()),
        ]);
        let resolve = |key: &str| resolve_task(&tasks, &names, key);
        assert_eq!(resolve("web").unwrap(), "123ab");
        assert_eq!(resolve("123c").unwrap(), "123cd");
        assert!(resolve("123").is_err());
        assert!(resolve("").is_err());
        assert!(resolve("missing").is_err());
        assert!(resolve("reserved").is_err());
        let collisions = HashMap::from([
            ("123a".into(), "123cd".into()),
            ("123c".into(), "123cd".into()),
        ]);
        assert!(resolve_task(&tasks, &collisions, "123a").is_err());
        assert_eq!(resolve_task(&tasks, &collisions, "123c").unwrap(), "123cd");
    }

    #[tokio::test]
    async fn readiness_tracks_the_task_even_while_the_host_listener_stays_open() {
        let ip = Ipv4Addr::LOCALHOST;
        let forwarder = TcpListener::bind((ip, 0)).await.unwrap();
        let task = TcpListener::bind((ip, 0)).await.unwrap();
        let host = forwarder.local_addr().unwrap().port();
        let target = task.local_addr().unwrap().port();
        let ports = [PublishedPort {
            protocol: Default::default(),
            host,
            target,
            peer_address: None,
        }];
        assert!(probe_published_port(ip, &ports, host).await);
        assert!(!probe_published_port(ip, &ports, target).await);
        drop(task);
        assert!(TcpStream::connect((ip, host)).await.is_ok());
        assert!(!probe_published_port(ip, &ports, host).await);
    }
}
