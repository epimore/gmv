use anyhow::{Context, Result, anyhow, ensure};
use base::serde_json::{self, Value, json};
use rcgen::{BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair};
use reqwest::{Client, RequestBuilder, Response, StatusCode, header};
use sha2::{Digest, Sha256};
use std::{
    env, fs,
    net::{Ipv4Addr, TcpListener},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tokio::{
    process::{Child, Command},
    time::{sleep, timeout},
};
use uuid::Uuid;

pub(super) const PREFIX: &str = "/api/v2/onvif/session-nodes/camera-lab";
pub(super) const ADMIN: &str = "onvif-smoke";

pub(super) fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

pub(super) fn id() -> String {
    Uuid::now_v7().to_string()
}

pub(super) fn enabled(name: &str) -> bool {
    env::var_os(name).is_some_and(|value| value == "1")
}

pub(super) fn ports<const N: usize>() -> [u16; N] {
    let listeners: [_; N] =
        std::array::from_fn(|_| TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap());
    listeners
        .each_ref()
        .map(|listener| listener.local_addr().unwrap().port())
}

pub(super) struct Network {
    pub session: Ipv4Addr,
    pub stream: Ipv4Addr,
    pub camera: Ipv4Addr,
    namespace: Option<Child>,
}

impl Network {
    pub async fn new() -> Result<Self> {
        if !enabled("GMV_ONVIF_ISOLATED") {
            return Ok(Self {
                session: Ipv4Addr::LOCALHOST,
                stream: Ipv4Addr::LOCALHOST,
                camera: Ipv4Addr::LOCALHOST,
                namespace: None,
            });
        }

        let mut namespace = Command::new("unshare")
            .args(["--net", "sleep", "infinity"])
            .kill_on_drop(true)
            .spawn()
            .context("start Stream network namespace")?;
        let pid = namespace.id().context("Stream namespace PID")?.to_string();
        let own = fs::read_link("/proc/self/ns/net")?;
        let parent = env::var_os("GMV_ONVIF_NET_CHILD").context("missing parent namespace")?;
        ensure!(
            own != Path::new(&parent),
            "isolated test must run in its child namespace"
        );
        let path = format!("/proc/{pid}/ns/net");
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if fs::read_link(&path).is_ok_and(|other| other != own) {
                break;
            }
            ensure!(
                namespace.try_wait()?.is_none() && Instant::now() < deadline,
                "Stream namespace not ready"
            );
            sleep(Duration::from_millis(20)).await;
        }
        for args in [
            &["link", "set", "lo", "up"][..],
            &[
                "link",
                "add",
                "session-link",
                "type",
                "veth",
                "peer",
                "name",
                "stream-link",
            ],
            &["link", "set", "stream-link", "netns", &pid],
            &["address", "add", "192.0.2.1/30", "dev", "session-link"],
            &["link", "set", "session-link", "up"],
            &["address", "add", "198.51.100.6/32", "dev", "lo"],
        ] {
            ensure!(
                Command::new("ip").args(args).status().await?.success(),
                "configure test network: {args:?}"
            );
        }
        let network = Self {
            session: "192.0.2.1".parse()?,
            stream: "192.0.2.2".parse()?,
            camera: "198.51.100.6".parse()?,
            namespace: Some(namespace),
        };
        for args in [
            &["address", "add", "192.0.2.2/30", "dev", "stream-link"][..],
            &["link", "set", "lo", "up"],
            &["link", "set", "stream-link", "up"],
            &[
                "route",
                "add",
                "198.51.100.6/32",
                "via",
                "192.0.2.1",
                "dev",
                "stream-link",
            ],
        ] {
            ensure!(
                network
                    .stream_command(Path::new("ip"))
                    .args(args)
                    .status()
                    .await?
                    .success(),
                "configure Stream network: {args:?}"
            );
        }
        Ok(network)
    }

    fn stream_command(&self, executable: &Path) -> Command {
        if let Some(pid) = self.namespace.as_ref().and_then(Child::id) {
            let mut command = Command::new("nsenter");
            command
                .arg(format!("--net=/proc/{pid}/ns/net"))
                .arg("--")
                .arg(executable);
            command
        } else {
            Command::new(executable)
        }
    }
}

pub(super) struct Deployment<'a> {
    pub directory: tempfile::TempDir,
    pub origin: String,
    pub session_endpoint: String,
    pub stream_origin: String,
    pub stream_rpc: String,
    pub network: &'a Network,
    pub(super) guard: Value,
    session: Value,
    pub(super) stream: Value,
    pub(super) bus_cut: Option<tokio::sync::watch::Sender<bool>>,
    pub(super) avai_fingerprint: String,
    pub(super) stream_fingerprint: String,
    pub admin_password: String,
    pub device_password: String,
}

impl<'a> Deployment<'a> {
    pub fn new(network: &'a Network, live: bool) -> Result<Self> {
        let directory = tempfile::Builder::new()
            .prefix("gmv-onvif-smoke-")
            .tempdir()?;
        let path = directory.path();
        let [
            guard_fingerprint,
            session_fingerprint,
            stream_fingerprint,
            avai_fingerprint,
        ] = certificates(path, network)?;
        let admin_password = id();
        let device_password = id();
        let credentials = path.join("credentials");
        fs::create_dir(&credentials)?;
        write_private(
            &credentials.join("camera"),
            &serde_json::to_vec(&json!({
                "username": "fixture", "password": device_password,
                "device_ips": [network.camera], "authentication": "ws_security"
            }))?,
        )?;

        let [web, bus, catalog, stream_rpc, pull, http, passive, rtc] = ports();
        let origin = format!("http://127.0.0.1:{web}");
        let session_endpoint = format!("https://{}:{catalog}", network.session);
        let stream_endpoint = format!("https://{}:{pull}", network.stream);
        let stream_origin = format!("http://{}:{http}", network.stream);

        let guard_bus = if network.namespace.is_some() {
            "0.0.0.0"
        } else {
            "127.0.0.1"
        };
        let mut guard = json!({"log": {"file":false,"level":"warn"}, "guard": {
            "http": {"bind_addr": format!("127.0.0.1:{web}"), "origins": [origin], "tls": {"enabled": false},
                "ui_dist_dir": root().join("guard/ui/dist"),
                "onvif_catalog": {"ca_certificate": "ca.pem", "client_certificate": "guard.pem",
                    "client_private_key": "guard.key", "endpoints": {"camera-lab": session_endpoint},
                    "media_origins": [stream_origin]}},
            "grpc": {"bind_addr": format!("{guard_bus}:{bus}"), "tls": {"enabled": false}},
            "registry": {"node_check_enabled": true, "allowed_nodes": [
                {"id": "camera-lab", "kind": "session-onvif"}, {"id": "stream-lab", "kind": "stream"}]},
            "database": {"backend": "sqlite", "sqlite": {"path": path.join("guard.db")}},
            "bootstrap": {"admin": {"username": ADMIN, "pass": admin_password, "local_login_only": true}}
        }});
        let mut session = json!({"log": {"file":false,"level":"warn"}, "onvif": {
            "node_id": "camera-lab", "zone": "lab", "listen": format!("{}:{catalog}", network.session),
            "advertised_host": network.session, "advertised_port": catalog, "guard_endpoint": format!("http://127.0.0.1:{bus}"),
            "server_certificate": "onvif.pem", "server_private_key": "onvif.key", "client_ca": "ca.pem",
            "guard_client_cert_sha256": guard_fingerprint, "database": path.join("onvif.db"),
            "credentials_dir": credentials, "allowed_device_networks": [format!("{}/32", network.camera)],
            "discovery_interfaces": ["127.0.0.1"]
        }});
        if live {
            session["onvif"]["live"] = json!({"ca": "ca.pem", "certificate": "onvif.pem", "private_key": "onvif.key",
                "allow_legacy_md5": enabled("GMV_ONVIF_LEGACY_MD5"),
                "streams": {"stream-lab": {"endpoint": stream_endpoint, "certificate_sha256": stream_fingerprint}}});
        }
        let mut stream = json!({"log": {"file":false,"level":"warn"}, "stream": {}, "guard": {"endpoint": format!("http://{}:{bus}", network.session)}, "server": {
            "installation_id": "onvif-smoke", "name": "stream-lab",
            "http": {"listen_addr": format!("{}:{http}", network.stream), "public_url": stream_origin, "allowed_origins": [origin]},
            "grpc": {"listen_addr": format!("{}:{stream_rpc}", network.stream), "advertised_url": format!("http://{}:{stream_rpc}", network.stream)},
            "media": {"mode": "single", "listen_ip": network.stream, "advertised_host": network.stream, "port": passive},
            "onvif_pull": {"listen": format!("{}:{pull}", network.stream), "advertised": stream_endpoint, "zone": "lab",
                "server_ca": "ca.pem", "certificate": "stream.pem", "private_key": "stream.key", "client_ca": "ca.pem",
                "client_certificate": "stream.pem", "client_private_key": "stream.key",
                "sessions": {"camera-lab": {"authority": session_endpoint, "certificate_sha256": session_fingerprint}}}
        }});
        if live && enabled("GMV_ONVIF_RTC") {
            guard["guard"]["http"]["rtc"] = json!({
                "ca":"ca.pem", "certificate":"guard.pem", "private_key":"guard.key",
                "streams":{"stream-lab":format!("https://{}:{rtc}",network.stream)}
            });
            let media_ip: Ipv4Addr = env::var("GMV_RTC_MEDIA_IP")
                .unwrap_or_else(|_| network.stream.to_string())
                .parse()?;
            ensure!(
                media_ip.is_private() || media_ip.is_loopback(),
                "RTC local address"
            );
            stream["server"]["rtc"] = json!({
                "listen": format!("{}:{rtc}",network.stream), "media_ip":media_ip,
                "certificate":"stream.pem", "private_key":"stream.key", "client_ca":"ca.pem",
                "guard_certificate_sha256":guard_fingerprint
            });
        }
        Ok(Self {
            directory,
            origin,
            session_endpoint,
            stream_origin,
            stream_rpc: format!("http://{}:{stream_rpc}", network.stream),
            network,
            guard,
            session,
            stream,
            bus_cut: None,
            stream_fingerprint,
            avai_fingerprint,
            admin_password,
            device_password,
        })
    }

    pub fn start_turn(&mut self) -> Result<Child> {
        let directory = self.directory.path();
        let [port] = ports();
        let ip: Ipv4Addr = field(&self.stream["server"]["rtc"], "media_ip").parse()?;
        ensure!(
            ip.is_private() || ip.is_loopback(),
            "local TURN fixture only"
        );
        let _bound = std::net::UdpSocket::bind((ip, 0))?;
        let loopback = if ip.is_loopback() {
            "allow-loopback-peers\n"
        } else {
            ""
        };
        let key = format!("{}{}", id(), id());
        write_private(&directory.join("turn.key"), key.as_bytes())?;
        self.guard["guard"]["http"]["rtc"]["turn"] =
            json!({"secret_file":"turn.key","address":format!("{ip}:{port}")});
        let config = format!(
            "no-cli\nno-tls\nno-dtls\nno-multicast-peers\nno-tcp-relay\nrealm=lab.invalid\nuse-auth-secret\nstatic-auth-secret={key}\nlistening-ip={ip}\nrelay-ip={ip}\nlistening-port={port}\n{loopback}denied-peer-ip=0.0.0.0-255.255.255.255\nallowed-peer-ip={ip}\nrelay-threads=1\ntotal-quota=8\nmin-port=21000\nmax-port=21031\npidfile=turn.pid\nlog-file=stdout\n"
        );
        write_private(&directory.join("turn.conf"), config.as_bytes())?;
        let mut command = Command::new("turnserver");
        if let Some(path) = env::var_os("GMV_TEST_TURN_LIB") {
            command.env("LD_LIBRARY_PATH", path);
        }
        command
            .args(["-c", "turn.conf"])
            .current_dir(directory)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("start local coturn")
    }

    pub fn session_guard_fingerprint(&self) -> &str {
        self.session["onvif"]["guard_client_cert_sha256"]
            .as_str()
            .unwrap()
    }

    pub fn start_guard_at_video_checkpoint(&self, stage: &str) -> Result<Daemon> {
        self.start_process("gmv-guard-server", &self.guard, Some(stage))
    }

    pub fn start_guard(&self) -> Result<Daemon> {
        self.start("gmv-guard-server", &self.guard)
    }

    pub fn start_session(&self) -> Result<Daemon> {
        self.start("gmv-session-onvif", &self.session)
    }

    pub fn start_stream(&self) -> Result<Daemon> {
        self.start("gmv-stream", &self.stream)
    }

    pub fn start(&self, name: &str, config: &Value) -> Result<Daemon> {
        self.start_process(name, config, None)
    }

    fn start_process(
        &self,
        name: &str,
        config: &Value,
        video_checkpoint: Option<&str>,
    ) -> Result<Daemon> {
        let directory = self.directory.path();
        let config_path = directory.join(format!("{name}.yml"));
        write_private(&config_path, &serde_json::to_vec(config)?)?;
        let log_path = directory.join(format!("{name}.log"));
        let log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&log_path)?;
        let binary = if name == "avai" {
            directory.join("avai-release/bin/avai")
        } else {
            env::var_os("GMV_TEST_BIN_DIR")
                .map_or_else(|| root().join("target/debug"), PathBuf::from)
                .join(name)
        };
        ensure!(
            binary.is_file(),
            "build the service before running process tests: {}",
            binary.display()
        );
        let mut command = if name == "gmv-stream" {
            self.network.stream_command(&binary)
        } else {
            Command::new(binary)
        };
        if let Some(stage) = video_checkpoint {
            command.env("GMV_TEST_VIDEO_CHECKPOINT", stage);
        }
        let child = command
            .args(["start", "-c"])
            .arg(config_path)
            .current_dir(directory)
            .stdout(log.try_clone()?)
            .stderr(log)
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("start {name}"))?;
        Ok(Daemon {
            child,
            name: name.to_owned(),
            log_path,
        })
    }
}

fn certificates(path: &Path, network: &Network) -> Result<[String; 4]> {
    use ExtendedKeyUsagePurpose::{ClientAuth, ServerAuth};
    let mut params = CertificateParams::default();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let key = KeyPair::generate()?;
    fs::write(path.join("ca.pem"), params.self_signed(&key)?.pem())?;
    let ca = Issuer::new(params, key);
    let leaf = |name: &str, hosts: Vec<String>, usages| -> Result<String> {
        let mut params = CertificateParams::new(hosts)?;
        params.extended_key_usages = usages;
        let key = KeyPair::generate()?;
        let certificate = params.signed_by(&key, &ca)?;
        fs::write(path.join(format!("{name}.pem")), certificate.pem())?;
        write_private(
            &path.join(format!("{name}.key")),
            key.serialize_pem().as_bytes(),
        )?;
        Ok(format!("{:x}", Sha256::digest(certificate.der())))
    };
    let guard_fingerprint = leaf("guard", vec![], vec![ClientAuth])?;
    let session_fingerprint = leaf(
        "onvif",
        vec![network.session.to_string()],
        vec![ServerAuth, ClientAuth],
    )?;
    let mut stream_hosts = vec![network.stream.to_string()];
    if enabled("GMV_VIDEO_BREAK_TRANSPORT") && network.stream != Ipv4Addr::LOCALHOST {
        stream_hosts.push(Ipv4Addr::LOCALHOST.to_string());
    }
    let stream_fingerprint = leaf("stream", stream_hosts, vec![ServerAuth, ClientAuth])?;
    let avai_fingerprint = leaf("avai", vec![], vec![ClientAuth])?;
    Ok([
        guard_fingerprint,
        session_fingerprint,
        stream_fingerprint,
        avai_fingerprint,
    ])
}

fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write as _;
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?
        .write_all(data)?;
    Ok(())
}

pub(super) struct Daemon {
    child: Child,
    name: String,
    log_path: PathBuf,
}

impl Daemon {
    pub fn suspend(&self, suspended: bool) -> Result<()> {
        use nix::{
            sys::signal::{Signal, kill},
            unistd::Pid,
        };
        let pid = i32::try_from(self.child.id().context("service PID")?)?;
        kill(
            Pid::from_raw(pid),
            if suspended {
                Signal::SIGSTOP
            } else {
                Signal::SIGCONT
            },
        )?;
        Ok(())
    }

    pub async fn video_checkpoint(&mut self, stage: &str) -> Result<()> {
        let marker = format!("live video fault checkpoint: {stage}");
        timeout(Duration::from_secs(10), async {
            loop {
                self.running()?;
                if fs::read_to_string(&self.log_path)?.contains(&marker) {
                    return Ok::<(), anyhow::Error>(());
                }
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .with_context(|| format!("Guard did not reach {stage} checkpoint"))?
    }

    pub fn peak_rss_kib(&self) -> Result<u64> {
        let pid = self.child.id().context("service PID")?;
        let status = fs::read_to_string(format!("/proc/{pid}/status"))?;
        let peak = status
            .lines()
            .find_map(|line| line.strip_prefix("VmHWM:"))
            .and_then(|line| line.split_whitespace().next())
            .context("service peak RSS")?;
        Ok(peak.parse()?)
    }

    pub async fn crash(mut self) -> Result<()> {
        use std::os::unix::process::ExitStatusExt;

        self.child.start_kill()?;
        let status = timeout(Duration::from_secs(10), self.child.wait()).await??;
        ensure!(
            status.signal() == Some(nix::libc::SIGKILL),
            "{} exited with {status}",
            self.name
        );
        Ok(())
    }

    pub async fn stop(mut self) -> Result<()> {
        use nix::{
            sys::signal::{Signal, kill},
            unistd::Pid,
        };
        if let Some(pid) = self.child.id() {
            kill(Pid::from_raw(i32::try_from(pid)?), Signal::SIGTERM)?;
        }
        let status = timeout(Duration::from_secs(25), self.child.wait())
            .await
            .with_context(|| format!("{} shutdown timed out", self.name))??;
        ensure!(status.success(), "{} exited with {status}", self.name);
        Ok(())
    }

    fn running(&mut self) -> Result<()> {
        if let Some(status) = self.child.try_wait()? {
            let log = fs::read_to_string(&self.log_path).unwrap_or_default();
            let tail = log.lines().rev().take(8).collect::<Vec<_>>();
            anyhow::bail!(
                "{} exited during startup with {status}: {}",
                self.name,
                tail.join("\n")
            );
        }
        Ok(())
    }
}

pub(super) struct Guard {
    client: Client,
    origin: String,
    cookie: String,
    csrf: String,
}

impl Guard {
    pub async fn connect(
        deployment: &Deployment<'_>,
        live: bool,
        daemons: Vec<&mut Daemon>,
    ) -> Result<Self> {
        Self::connect_when(deployment, live, None, daemons).await
    }

    pub async fn connect_gb(
        deployment: &Deployment<'_>,
        node: &str,
        daemons: Vec<&mut Daemon>,
    ) -> Result<Self> {
        Self::connect_when(deployment, false, Some(node), daemons).await
    }

    async fn connect_when(
        deployment: &Deployment<'_>,
        live: bool,
        gb_node: Option<&str>,
        mut daemons: Vec<&mut Daemon>,
    ) -> Result<Self> {
        let mut guard = Self {
            client: Client::builder()
                .no_proxy()
                .connect_timeout(Duration::from_secs(2))
                .timeout(Duration::from_secs(30))
                .build()?,
            origin: deployment.origin.clone(),
            cookie: String::new(),
            csrf: String::new(),
        };
        let deadline = Instant::now() + Duration::from_secs(25);
        loop {
            for daemon in &mut daemons {
                daemon.running()?;
            }
            if guard.cookie.is_empty() {
                let _ = guard.login(&deployment.admin_password).await;
            }
            if !guard.cookie.is_empty() {
                if let Some(gb_node) = gb_node {
                    if guard.get("/api/v2/nodes").await.is_ok_and(|nodes| {
                        nodes.as_array().is_some_and(|nodes| {
                            [gb_node, "stream-lab", "avai-lab"].into_iter().all(|id| {
                                nodes.iter().any(|node| {
                                    node["node_id"] == id
                                        && node["connection"] == "CONNECTED"
                                        && node["health"] == "READY"
                                        && node["scheduling"] == "ENABLED"
                                        && (id != "avai-lab"
                                            || node["capabilities"].as_array().is_some_and(
                                                |caps| {
                                                    caps.iter()
                                                        .any(|cap| cap == "video.motion.test")
                                                },
                                            ))
                                        && (id != "stream-lab"
                                            || node["business_metrics"]["media_ports_total"]
                                                .as_str()
                                                .and_then(|total| total.parse::<u64>().ok())
                                                .is_some_and(|total| total > 0))
                                })
                            })
                        })
                    }) {
                        return Ok(guard);
                    }
                    ensure!(
                        Instant::now() < deadline,
                        "GB28181 process registration timed out"
                    );
                    sleep(Duration::from_millis(200)).await;
                    continue;
                }
                let ready = !live
                    || guard.get("/api/v2/nodes").await.is_ok_and(|nodes| {
                        nodes.as_array().is_some_and(|list| {
                            list.iter().any(|node| {
                                node["connection"] == "CONNECTED"
                                    && node["capabilities"].as_array().is_some_and(|caps| {
                                        caps.iter().any(|cap| cap == "onvif.pull.tcp")
                                    })
                            })
                        })
                    });
                if ready
                    && guard
                        .get(&format!("{PREFIX}/credential-refs"))
                        .await
                        .is_ok()
                {
                    return Ok(guard);
                }
            }
            ensure!(
                Instant::now() < deadline,
                "ONVIF process registration timed out"
            );
            sleep(Duration::from_millis(200)).await;
        }
    }

    async fn login(&mut self, password: &str) -> Result<()> {
        let reply = self
            .client
            .post(format!("{}/api/v2/auth/login", self.origin))
            .header(header::ORIGIN, &self.origin)
            .json(&json!({"username": ADMIN, "password": password}))
            .send()
            .await?;
        let cookie = reply
            .headers()
            .get(header::SET_COOKIE)
            .context("Guard login cookie")?
            .to_str()?
            .split(';')
            .next()
            .context("Guard session cookie")?
            .to_owned();
        let response = json_response(reply).await?;
        field(&response, "csrf_token").clone_into(&mut self.csrf);
        self.cookie = cookie;
        Ok(())
    }

    pub async fn get(&self, path: &str) -> Result<Value> {
        json_response(self.request(reqwest::Method::GET, path).send().await?).await
    }

    pub async fn post(&self, path: &str, body: Value) -> Result<Value> {
        json_response(
            self.request(reqwest::Method::POST, path)
                .json(&body)
                .send()
                .await?,
        )
        .await
    }

    pub async fn post_until_timeout(&self, path: &str, body: &Value) -> Result<()> {
        let result = self
            .request(reqwest::Method::POST, path)
            .timeout(Duration::from_millis(150))
            .json(body)
            .send()
            .await;
        ensure!(
            matches!(result, Err(error) if error.is_timeout()),
            "create response arrived before loss was injected"
        );
        Ok(())
    }

    pub async fn post_status(&self, path: &str, body: Value) -> Result<StatusCode> {
        Ok(self
            .request(reqwest::Method::POST, path)
            .json(&body)
            .send()
            .await?
            .status())
    }

    pub async fn media(&self, endpoint: &str) -> Result<Response> {
        self.media_for(endpoint, Duration::from_secs(10)).await
    }

    pub async fn media_for(&self, endpoint: &str, duration: Duration) -> Result<Response> {
        // reqwest errors can carry the complete playback URL.
        self.client
            .get(endpoint)
            .header(header::ORIGIN, &self.origin)
            .timeout(duration)
            .send()
            .await
            .map_err(|_| anyhow!("media download failed"))
    }

    pub fn unsigned(&self, method: reqwest::Method, path: &str) -> RequestBuilder {
        self.client
            .request(method, format!("{}{path}", self.origin))
    }

    fn request(&self, method: reqwest::Method, path: &str) -> RequestBuilder {
        self.unsigned(method, path)
            .header(header::ORIGIN, &self.origin)
            .header(header::COOKIE, &self.cookie)
            .header("x-csrf-token", &self.csrf)
    }
}

pub(super) async fn json_response(reply: Response) -> Result<Value> {
    let status = reply.status();
    let value: Value = reply.json().await.context("decode Guard response")?;
    ensure!(
        status.is_success(),
        "Guard HTTP {status}: {} {}",
        value["code"],
        value["message"]
    );
    Ok(value)
}

pub(super) fn field<'a>(value: &'a Value, name: &str) -> &'a str {
    value[name]
        .as_str()
        .unwrap_or_else(|| panic!("missing {name}"))
}
