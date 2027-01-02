//! Resolve on the user's machine. Never send a full environment, source file
//! or extension map to the Linux VM.
use crate::Result;
use clap::{Args, Subcommand};
use roka_compose::{ComposeFile, Environment, Options, Plan, Selection, read_env_file};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
pub(crate) mod macos;
#[cfg(target_os = "linux")]
pub(crate) use linux::run;

#[derive(Clone, Args, Serialize, Deserialize)]
pub(crate) struct Compose {
    /// Compose file (repeatable, '-' for stdin)
    #[arg(short = 'f', long = "file")]
    #[serde(skip)]
    files: Vec<PathBuf>,
    /// Override the project name
    #[arg(short = 'p', long)]
    #[serde(skip)]
    project_name: Option<String>,
    /// Base for relative paths and file discovery
    #[arg(long)]
    #[serde(skip)]
    project_directory: Option<PathBuf>,
    /// Read substitution variables from this file (repeatable)
    #[arg(long)]
    #[serde(skip)]
    env_file: Vec<PathBuf>,
    /// Enable services in a profile (repeatable)
    #[arg(long)]
    #[serde(skip)]
    profile: Vec<String>,
    #[command(subcommand)]
    action: Action,
    #[arg(skip)]
    pub(crate) plan: Option<Plan>,
}

#[derive(Clone, Subcommand, Serialize, Deserialize)]
enum Action {
    /// Validate and print the resolved Compose file
    Config {
        #[arg(long, default_value="yaml", value_parser=["yaml","json"])]
        format: String,
        #[arg(long)]
        services: bool,
        #[arg(short, long)]
        quiet: bool,
    },
    /// Build and tag local service images
    Build {
        #[arg(long)]
        no_cache: bool,
        #[arg(long)]
        pull: bool,
        /// Publish each service image including all declared build platforms
        #[arg(long)]
        push: bool,
        services: Vec<String>,
    },
    /// Pull registry images
    Pull { services: Vec<String> },
    /// Create or reconcile services, then follow their output
    Up {
        #[arg(short = 'd', long)]
        detach: bool,
        /// Wait until running or healthy (implies --detach)
        #[arg(long)]
        wait: bool,
        /// Share published HTTP services on the LAN with mDNS (attached mode only)
        #[arg(long, num_args=0..=1, require_equals=true, conflicts_with_all = ["detach", "wait"])]
        #[serde(skip)]
        mdns: Option<Option<std::net::Ipv4Addr>>,
        #[arg(long, default_value_t = 120)]
        wait_timeout: u64,
        #[command(flatten)]
        #[serde(flatten)]
        reconcile: Reconcile,
    },
    /// Compare services with running replicas without building, pulling or mutating
    Plan {
        #[arg(long,default_value="table", value_parser=["table","json"])]
        format: String,
        #[command(flatten)]
        #[serde(flatten)]
        reconcile: Reconcile,
    },
    /// Stop and remove project containers, preserving volumes by default
    Down {
        /// Permanently remove declared named volumes
        #[arg(short = 'v', long)]
        volumes: bool,
        #[arg(long)]
        remove_orphans: bool,
        #[arg(short, long)]
        timeout: Option<u64>,
    },
    /// Show project containers
    Ps {
        #[arg(short, long)]
        all: bool,
        #[arg(short, long)]
        quiet: bool,
        #[arg(long,default_value="table", value_parser=["table","json"])]
        format: String,
        services: Vec<String>,
    },
    /// Show project logs
    Logs {
        #[arg(short, long)]
        follow: bool,
        #[arg(long)]
        tail: Option<usize>,
        /// Include lines received since a duration ago (10m) or RFC3339 instant
        #[arg(long,value_parser=roka_oci::client::parse_since)]
        #[serde(default)]
        since: Option<std::time::SystemTime>,
        /// Prefix each line with its UTC ingestion time
        #[arg(long)]
        #[serde(default)]
        timestamps: bool,
        #[arg(long)]
        no_log_prefix: bool,
        services: Vec<String>,
    },
    /// Start existing containers
    Start { services: Vec<String> },
    /// Stop containers without removing them
    Stop {
        #[arg(short, long)]
        timeout: Option<u64>,
        services: Vec<String>,
    },
    /// Restart existing containers
    Restart {
        #[arg(short, long)]
        timeout: Option<u64>,
        services: Vec<String>,
    },
    /// Show the loopback address of a published port
    Port {
        #[arg(long, default_value_t = 1)]
        index: u32,
        service: String,
        private_port: u16,
        #[arg(long, default_value="tcp", value_parser=["tcp","udp"])]
        protocol: String,
    },
    /// Run a noninteractive command in a service
    Exec {
        #[arg(short = 'T', long)]
        no_tty: bool,
        #[arg(long, default_value_t = 1)]
        index: u32,
        service: String,
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    // The VM controller publishes loopback ports when the up request finishes.
    // Follow with a second request for attached output.
    #[command(skip)]
    Attach,
}

#[derive(Clone, Args, Serialize, Deserialize)]
struct Reconcile {
    /// Build images before starting
    #[arg(long, conflicts_with = "no_build")]
    build: bool,
    #[arg(long)]
    no_build: bool,
    #[arg(long)]
    force_recreate: bool,
    /// Start only the selected services
    #[arg(long)]
    no_deps: bool,
    /// Override the hostname inside a service's containers (repeatable)
    #[arg(long, value_name = "SERVICE=NAME")]
    #[serde(skip)]
    hostname: Vec<String>,
    /// Add a DNS alias on one project network (repeatable)
    #[arg(long, value_name = "SERVICE[@NETWORK]=NAME")]
    #[serde(skip)]
    network_alias: Vec<String>,
    /// Override replica counts (repeatable)
    #[arg(long, value_name = "SERVICE=N")]
    scale: Vec<String>,
    #[arg(long, conflicts_with = "services")]
    remove_orphans: bool,
    services: Vec<String>,
}
impl Action {
    fn reconcile(&self) -> Option<&Reconcile> {
        match self {
            Action::Up { reconcile, .. } | Action::Plan { reconcile, .. } => Some(reconcile),
            _ => None,
        }
    }

    fn build_mode(&self) -> roka_compose::BuildMode {
        use roka_compose::BuildMode;
        match self.reconcile() {
            Some(opts) if opts.build => BuildMode::Always,
            Some(opts) if opts.no_build => BuildMode::Never,
            _ => BuildMode::Missing,
        }
    }
}

fn discover(dir: &Path) -> Result<Vec<PathBuf>> {
    for base in dir.ancestors() {
        for name in [
            "compose.yaml",
            "compose.yml",
            "docker-compose.yaml",
            "docker-compose.yml",
        ] {
            let path = base.join(name);
            if path.is_file() {
                let mut paths = vec![path];
                if let Some(override_file) = [
                    "compose.override.yaml",
                    "compose.override.yml",
                    "docker-compose.override.yaml",
                    "docker-compose.override.yml",
                ]
                .into_iter()
                .map(|p| base.join(p))
                .find(|p| p.is_file())
                {
                    paths.push(override_file);
                }
                return Ok(paths);
            }
        }
    }
    Err("no Compose file found in this directory or its parents (use -f FILE)".into())
}

impl Compose {
    #[cfg(not(feature = "guest"))]
    pub(crate) fn mdns_session(&self) -> Result<Option<crate::domain::MdnsConfig>> {
        let Action::Up {
            detach, wait, mdns, ..
        } = &self.action
        else {
            return Ok(None);
        };
        let Some(ip) = *mdns else {
            return Ok(None);
        };
        if *detach || *wait {
            return Err("--mdns requires attached mode".into());
        }
        let plan = self.plan.as_ref().ok_or("missing Compose plan")?;
        let mut targets = Vec::new();
        for service in &plan.services {
            let container_name = service.request.name.as_deref();
            let simple = container_name.is_none() && service.replicas == 1;
            let service_name = service.name.to_ascii_lowercase().replace('_', "-");
            for index in 1..=service.replicas {
                let container = container_name
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("{}-{}-{}", plan.name, service.name, index));
                let host = if simple {
                    service_name.clone()
                } else {
                    container.clone()
                };
                targets.push((container, host));
            }
        }
        Ok(Some((ip, targets)))
    }

    /// Config is completely local, including when the VM isn't installed.
    pub fn prepare(&mut self) -> Result<bool> {
        let cwd = std::env::current_dir()?;
        let inherited: Environment = std::env::vars_os()
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
            .collect();
        // Compose loads the invocation's dotenv before discovery. With an
        // explicit -f the first file already establishes the project directory.
        let base = self
            .project_directory
            .as_deref()
            .or_else(|| self.files.first().and_then(|p| p.parent()))
            .map_or_else(|| cwd.clone(), |p| cwd.join(p))
            .canonicalize()?;
        let mut env = Environment::new();
        if self.env_file.is_empty() {
            let path = base.join(".env");
            if path.try_exists()? {
                env = read_env_file(path, &inherited)?;
            }
        } else {
            for path in &self.env_file {
                let mut scope = env.clone();
                scope.extend(inherited.clone());
                env.extend(read_env_file(path, &scope)?);
            }
        }
        env.extend(inherited);
        if self.files.is_empty() {
            self.files = if let Some(paths) = env.get("COMPOSE_FILE") {
                let separator = env
                    .get("COMPOSE_PATH_SEPARATOR")
                    .map(String::as_str)
                    .unwrap_or(":");
                if separator.is_empty() || paths.split(separator).any(str::is_empty) {
                    return Err("empty Compose file path or separator".into());
                }
                paths.split(separator).map(PathBuf::from).collect()
            } else {
                discover(&base)?
            };
        }
        let mut files = vec![];
        for path in &self.files {
            files.push(if path == Path::new("-") {
                ComposeFile::parse(std::io::read_to_string(std::io::stdin())?)?
            } else {
                ComposeFile::read(path)?
            });
        }
        let dir = self
            .project_directory
            .take()
            .unwrap_or_else(|| cwd.join(self.files[0].parent().unwrap_or(Path::new("."))));
        let mut options = Options::new(dir.canonicalize()?);
        // A redirected project can provide defaults, but must not override
        // the caller's dotenv or redirect discovery a second time.
        if self.env_file.is_empty() && options.directory != base {
            let path = options.directory.join(".env");
            if path.try_exists()? {
                options.environment = read_env_file(path, &env)?;
            }
        }
        options.environment.extend(env);
        options.name = self.project_name.take();
        options.profiles = std::mem::take(&mut self.profile);
        if let Some(profiles) = options.environment.get("COMPOSE_PROFILES") {
            options
                .profiles
                .extend(profiles.split(',').map(|s| s.trim().to_owned()));
        }
        let (services, deps) = match &self.action {
            Action::Up { reconcile: r, .. } | Action::Plan { reconcile: r, .. } => {
                (r.services.as_slice(), !r.no_deps)
            }
            Action::Build { services, .. }
            | Action::Pull { services }
            | Action::Ps { services, .. }
            | Action::Logs { services, .. }
            | Action::Start { services }
            | Action::Stop { services, .. }
            | Action::Restart { services, .. } => (services.as_slice(), false),
            Action::Exec { service, .. } | Action::Port { service, .. } => {
                (std::slice::from_ref(service), false)
            }
            _ => (&[][..], false),
        };
        // Explicit service selection activates its profile.
        for file in &files {
            for name in services {
                if let Some(service) = file.service(name)
                    && let Some(profiles) = service["profiles"].as_array()
                {
                    options
                        .profiles
                        .extend(profiles.iter().filter_map(|p| p.as_str().map(String::from)));
                }
            }
        }
        let mut project = if matches!(self.action, Action::Config { .. }) {
            options.resolve(&files)?
        } else {
            options.resolve_deferred(&files)?
        };
        if let Some(Reconcile { scale, .. }) = self.action.reconcile() {
            for setting in scale {
                let (service, count) =
                    setting.split_once('=').ok_or("--scale expects SERVICE=N")?;
                let s = project.model["services"]
                    .get_mut(service)
                    .ok_or_else(|| format!("unknown service '{service}'"))?;
                s["scale"] =
                    serde_json::json!(count.parse::<u32>().map_err(|_| "invalid replica count")?);
            }
        }
        let mut plan = if self.action.reconcile().is_none() {
            if services.is_empty() {
                project.full_operation_plan()?
            } else {
                project.operation_plan(services)?
            }
        } else if services.is_empty() {
            project.plan()?
        } else {
            project.plan_for(
                services,
                if deps {
                    Selection::WithDependencies
                } else {
                    Selection::Exact
                },
            )?
        };
        if let Some(Reconcile {
            hostname,
            network_alias,
            ..
        }) = self.action.reconcile()
        {
            for setting in hostname {
                let (service, value) = setting
                    .split_once('=')
                    .ok_or("--hostname expects SERVICE=NAME")?;
                let selected = plan
                    .service_mut(service)
                    .ok_or_else(|| format!("service '{service}' is not selected"))?;
                selected.request.set_hostname(value.into())?;
            }
            for setting in network_alias {
                let (target, alias) = setting
                    .split_once('=')
                    .ok_or("--network-alias expects SERVICE[@NETWORK]=NAME")?;
                let (service, network) = match target.split_once('@') {
                    Some((service, network)) => (service, Some(network)),
                    None => (target, None),
                };
                plan.add_network_alias(service, network, alias)?;
            }
        }
        if let Action::Config {
            format,
            services,
            quiet,
        } = &self.action
        {
            if !quiet {
                if *services {
                    for s in plan.services {
                        println!("{}", s.name);
                    }
                } else if format == "json" {
                    println!("{}", serde_json::to_string_pretty(&project.model)?);
                } else {
                    print!("{}", project.yaml()?);
                }
            }
            return Ok(true);
        }
        if let Action::Build { no_cache, pull, .. } = self.action {
            for build in plan
                .services
                .iter_mut()
                .filter_map(|s| s.build.as_mut())
                .chain(plan.build_inputs.values_mut())
            {
                build.no_cache |= no_cache;
                build.pull |= pull;
            }
        }
        self.plan = Some(plan);
        Ok(false)
    }

    #[cfg(any(target_os = "macos", test))]
    pub(crate) fn preview(&self) -> bool {
        matches!(self.action, Action::Plan { .. })
    }

    pub fn foreground(&self) -> bool {
        matches!(
            self.action,
            Action::Up {
                detach: false,
                wait: false,
                ..
            } | Action::Attach
        )
    }

    #[cfg(all(feature = "guest", target_os = "linux"))]
    pub fn published_project(&self) -> Option<String> {
        matches!(self.action, Action::Up { .. })
            .then(|| self.plan.as_ref().map(|p| p.name.clone()))
            .flatten()
    }

    #[cfg(any(target_os = "macos", feature = "guest", test))]
    pub fn changes_ports(&self) -> bool {
        matches!(self.action, Action::Up { .. } | Action::Down { .. })
    }
}
