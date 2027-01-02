use crate::Result;
use minato::{Config, Gateway, Lan, Routes};
use roka_oci::client::TaskSummary;
use std::{
    collections::BTreeMap,
    fs,
    net::{IpAddr, Ipv4Addr, UdpSocket},
    process::ExitCode,
    time::Duration,
};

#[derive(clap::Subcommand)]
pub(crate) enum Action {
    /// Serve HTTP on NAME.localhost (or HTTPS on NAME.test after setup)
    Serve {
        /// Local HTTP port (default 8088), overriding any .test setup (0 selects a free port)
        #[arg(long)]
        port: Option<u16>,
        /// Share named containers on the LAN as NAME.local (optionally --mdns=IP)
        #[arg(long, num_args=0..=1, require_equals=true, requires="containers")]
        mdns: Option<Option<Ipv4Addr>>,
        /// Running container names with optional container TCP port. Defaults to common web ports
        #[arg(value_name = "NAME[:PORT]")]
        containers: Vec<Selection>,
    },
    /// Install trusted .test HTTPS, DNS and port forwarding on this host (uses sudo)
    Setup {
        /// Undo this user's setup
        #[arg(long)]
        remove: bool,
        /// Print the platform setup script without making changes
        #[arg(long)]
        dry_run: bool,
    },
}

use roka_oci::domains::{Discovery, Selection};

pub(crate) fn run(action: Action) -> Result<ExitCode> {
    let mut config = Config::new("roka", roka_oci::data_dir().join("domains"));
    config.http_port = 8088;
    let enabled = config.directory.join("https");
    match action {
        Action::Setup { remove, dry_run } => {
            use minato::setup::Action::{Install, Remove};
            let setup = if remove { Remove } else { Install };
            if dry_run {
                print!("{}", setup.script(&config)?);
            } else {
                setup.apply(&config)?;
                if remove {
                    if enabled.try_exists()? {
                        fs::remove_file(enabled)?;
                    }
                } else {
                    fs::write(enabled, [])?;
                }
            }
        }
        Action::Serve {
            port,
            mdns,
            containers,
        } => {
            if let Some(port) = port {
                config.http_port = port;
            } else if enabled.try_exists()? {
                config = config.with_test_domains();
            }
            if let Some(ip) = mdns {
                config.lan = Some(Lan::new(match ip {
                    Some(ip) => ip,
                    None => lan_address()?,
                }));
            }
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(serve(config, containers))?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn lan_address() -> Result<Ipv4Addr> {
    // Ask the OS which interface it would use. No packet is sent.
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    socket.connect((Ipv4Addr::new(1, 1, 1, 1), 53))?;
    match socket.local_addr()?.ip() {
        IpAddr::V4(ip) if ip.is_private() || ip.is_link_local() => Ok(ip),
        _ => Err("specify a private interface with --mdns=IP".into()),
    }
}

async fn running() -> Result<Vec<TaskSummary>> {
    #[cfg(target_os = "macos")]
    return crate::machine::host::running().await;
    #[cfg(target_os = "linux")]
    Ok(roka_oci::client::ps(false).await?)
}

fn update(
    routes: &Routes,
    targets: BTreeMap<String, u16>,
    suffix: &str,
    lan: Option<u16>,
) -> Result<()> {
    let current = routes.list();
    for (name, old) in &current {
        if name != "roka" && targets.get(name) != Some(&old.port) {
            routes.remove(name)?;
        }
    }
    for (name, port) in targets {
        if current.get(&name).is_some_and(|r| r.port == port) {
            continue;
        }
        routes.add(&name, port)?;
        let scheme = if suffix == ".test" { "https" } else { "http" };
        println!("{scheme}://{name}{suffix} -> 127.0.0.1:{port}");
        if let Some(tls) = lan {
            routes.share(&name)?;
            println!("https://{name}.local:{tls}");
        }
    }
    Ok(())
}

async fn serve(config: Config, selection: Vec<Selection>) -> Result<()> {
    let secure = config.https.is_some();
    let gateway = Gateway::bind(config).await?;
    let suffix = if secure {
        ".test".to_string()
    } else {
        format!(".localhost:{}", gateway.http_addr()?.port())
    };
    let routes = gateway.routes();
    let lan = gateway.lan_https_addr().map(|addr| addr.port());
    let tasks = running().await?;
    let mut seen = std::collections::BTreeSet::new();
    for item in &selection {
        if !seen.insert(&item.name) {
            return Err(format!("select only one port per container: {}", item.name).into());
        }
        if !tasks.iter().any(|task| task.name == item.name) {
            return Err(format!("no running container named {}", item.name).into());
        }
    }
    let mut discovery = Discovery::default();
    let targets = discovery.routes(&tasks, &selection).await?;
    let index = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    routes.add("roka", index.local_addr()?.port())?;
    println!("{}://roka{suffix}", if secure { "https" } else { "http" });
    update(&routes, targets, &suffix, lan)?;
    if let Some(cert) = gateway.certificate() {
        println!(
            "{}\nLAN CA {}\nVerify SHA-256 {}",
            cert.qr_code()?,
            cert.url(),
            cert.fingerprint()
        );
    }
    if routes.list().len() == 1 {
        eprintln!("Waiting for containers with published web ports…");
    }
    tokio::select! {
        result = gateway.serve() => result?,
        result = watch(&routes, &selection, &suffix, lan, discovery) => result?,
        result = serve_index(index,&routes,&suffix) => result?,
        result = tokio::signal::ctrl_c() => result?,
    }
    Ok(())
}

async fn watch(
    routes: &Routes,
    selection: &[Selection],
    suffix: &str,
    lan: Option<u16>,
    mut discovery: Discovery,
) -> Result<()> {
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let tasks = tokio::time::timeout(Duration::from_secs(5), running()).await??;
        update(
            routes,
            discovery.routes(&tasks, selection).await?,
            suffix,
            lan,
        )?;
    }
}

// This route is never shared on the LAN. All link names have already
// passed Minato's DNS label validation, and the suffix is generated locally.
async fn serve_index(
    listener: tokio::net::TcpListener,
    routes: &Routes,
    suffix: &str,
) -> std::io::Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let scheme = if suffix == ".test" { "https" } else { "http" };
    loop {
        let (mut stream, _) = listener.accept().await?;
        let serve = async {
            let mut buf = [0; 4096];
            let mut used = 0;
            while used < buf.len() {
                let n = stream.read(&mut buf[used..]).await?;
                if n == 0 {
                    return Ok::<_, std::io::Error>(());
                }
                used += n;
                if buf[..used].windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            let mut body = String::from(
                r#"<!doctype html><meta charset="utf-8"><title>Roka</title><style>body{font:18px system-ui;max-width:42rem;margin:8vh auto;padding:1rem;color-scheme:light dark}li{margin:.8em 0}</style><h1>Local services</h1><ul>"#,
            );
            for name in routes.list().keys().filter(|n| *n != "roka") {
                body.push_str(&format!(
                    r#"<li><a href="{scheme}://{name}{suffix}/">{name}{suffix}</a></li>"#
                ));
            }
            body.push_str("</ul>");
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nConnection: close\r\nCache-Control: no-store\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            stream.write_all(head.as_bytes()).await?;
            if !buf.starts_with(b"HEAD ") {
                stream.write_all(body.as_bytes()).await?;
            }
            Ok(())
        };
        let _ = tokio::time::timeout(Duration::from_secs(2), serve).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn task(name: &str, ports: Vec<(u16, u16)>) -> TaskSummary {
        TaskSummary {
            name: name.into(),
            routing_labels: Default::default(),
            ports,
            udp_ports: vec![(9000, 80)],
            id: "id".into(),
            state: "running".into(),
            image: "app".into(),
        }
    }

    #[test]
    fn sharing_requires_explicit_names() {
        let parse = |args: &[&str]| {
            crate::Cli::try_parse_from(["roka", "domain", "serve"].iter().chain(args))
        };
        assert!(parse(&[]).is_ok());
        assert!(parse(&["--mdns"]).is_err());
        assert!(parse(&["--mdns", "web"]).is_ok());
        assert!(parse(&["--mdns=192.168.1.2", "web:80"]).is_ok());
        assert!(parse(&["web:0"]).is_err());
    }

    #[tokio::test]
    async fn discovery_uses_published_tcp_and_respects_selection() {
        let tasks = [
            task("shop_web-1", vec![(5001, 3000), (5002, 80)]),
            task("db", vec![(5433, 5432)]),
        ];
        assert_eq!(
            Discovery::default().routes(&tasks, &[]).await.unwrap(),
            BTreeMap::from([("shop-web-1".into(), 5002)])
        );
        assert_eq!(
            Discovery::default()
                .routes(&tasks, &["shop_web-1:3000".parse().unwrap()])
                .await
                .unwrap(),
            BTreeMap::from([("shop-web-1".into(), 5001)])
        );
        assert!(
            Discovery::default()
                .routes(&tasks, &["shop_web-1".parse().unwrap()])
                .await
                .is_err()
        );
        assert!(
            Discovery::default()
                .routes(&tasks, &["db:80".parse().unwrap()])
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn index_lists_only_live_services() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut config = Config::new("roka", tmp.path().join("unused"));
        config.http_port = 0;
        let gateway = Gateway::bind(config).await?;
        let routes = gateway.routes();
        let index = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = index.local_addr()?;
        routes.add("roka", addr.port())?;
        routes.add("api.shop", 3210)?;
        let live = routes.clone();
        let service =
            tokio::spawn(async move { serve_index(index, &live, ".localhost:8088").await });
        for present in [true, false] {
            let mut stream = tokio::net::TcpStream::connect(addr).await?;
            stream
                .write_all(b"GET / HTTP/1.1\r\nHost: roka.localhost\r\n\r\n")
                .await?;
            let mut response = String::new();
            stream.read_to_string(&mut response).await?;
            assert_eq!(
                response.contains("http://api.shop.localhost:8088/"),
                present
            );
            assert!(!response.contains("roka.localhost"));
            if present {
                routes.remove("api.shop")?;
            }
        }
        service.abort();
        Ok(())
    }

    #[tokio::test]
    async fn localhost_forwards_http_and_tracks_changes_without_installation() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut config = Config::new("roka", tmp.path().join("unused"));
        config.http_port = 0;
        let gateway = Gateway::bind(config).await?;
        assert!(gateway.certificate().is_none() && gateway.https_addr().is_none());
        let addr = gateway.http_addr()?;
        let routes = gateway.routes();
        let backend = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = backend.local_addr()?.port();
        let set = |port| {
            update(
                &routes,
                BTreeMap::from([("web".into(), port)]),
                ".localhost:8088",
                None,
            )
        };
        set(port)?;
        let server = tokio::spawn(gateway.serve());
        let responder = tokio::spawn(async move {
            let (mut stream, _) = backend.accept().await.unwrap();
            let mut buf = [0; 1024];
            assert!(stream.read(&mut buf).await.unwrap() > 0);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await
                .unwrap();
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
            client
                .write_all(b"GET / HTTP/1.1\r\nHost: web.localhost\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            let mut reply = String::new();
            client.read_to_string(&mut reply).await.unwrap();
            assert!(reply.ends_with("ok"), "{reply}");
            responder.await.unwrap();
        })
        .await?;
        set(1234)?;
        assert_eq!(routes.list()["web"].port, 1234);
        update(&routes, BTreeMap::new(), ".localhost:8088", None)?;
        assert!(routes.list().is_empty());
        server.abort();
        assert!(!tmp.path().join("unused").exists());
        Ok(())
    }
}
