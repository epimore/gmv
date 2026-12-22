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
    guard: Value,
    session: Value,
    stream: Value,
    pub admin_password: String,
    pub device_password: String,
}

impl<'a> Deployment<'a> {
    pub fn new(network: &'a Network, live: bool) -> Result<Self> {
        let directory = tempfile::Builder::new()
            .prefix("gmv-onvif-smoke-")
            .tempdir()?;
        let path = directory.path();
        let [guard_fingerprint, session_fingerprint, stream_fingerprint] =
            certificates(path, network)?;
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

        let [web, bus, catalog, stream_rpc, pull, stream_http, passive] = ports();
        let origin = format!("http://127.0.0.1:{web}");
        let session_endpoint = format!("https://{}:{catalog}", network.session);
        let stream_endpoint = format!("https://{}:{pull}", network.stream);
        let stream_origin = format!("http://{}:{stream_http}", network.stream);
        let log = json!({"file": false, "level": "warn"});
        let guard_bus = if network.namespace.is_some() {
            "0.0.0.0"
        } else {
            "127.0.0.1"
        };
        let guard = json!({"log": log, "guard": {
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
        let mut session = json!({"log": log, "onvif": {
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
        let stream = json!({"log": log, "stream": {}, "guard": {"endpoint": format!("http://{}:{bus}", network.session)}, "server": {
            "installation_id": "onvif-smoke", "name": "stream-lab",
            "http": {"listen_addr": format!("{}:{stream_http}", network.stream), "public_url": stream_origin, "allowed_origins": [origin]},
            "grpc": {"listen_addr": format!("{}:{stream_rpc}", network.stream), "advertised_url": format!("http://{}:{stream_rpc}", network.stream)},
            "media": {"mode": "single", "listen_ip": network.stream, "advertised_host": network.stream, "port": passive},
            "onvif_pull": {"listen": format!("{}:{pull}", network.stream), "advertised": stream_endpoint, "zone": "lab",
                "server_ca": "ca.pem", "certificate": "stream.pem", "private_key": "stream.key", "client_ca": "ca.pem",
                "client_certificate": "stream.pem", "client_private_key": "stream.key",
                "sessions": {"camera-lab": {"authority": session_endpoint, "certificate_sha256": session_fingerprint}}}
        }});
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
            admin_password,
            device_password,
        })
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

    fn start(&self, name: &str, config: &Value) -> Result<Daemon> {
        let directory = self.directory.path();
        let config_path = directory.join(format!("{name}.yml"));
        write_private(&config_path, &serde_json::to_vec(config)?)?;
        let log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(directory.join(format!("{name}.log")))?;
        let binary = env::var_os("GMV_TEST_BIN_DIR")
            .map_or_else(|| root().join("target/debug"), PathBuf::from)
            .join(name);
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
        })
    }
}

fn certificates(path: &Path, network: &Network) -> Result<[String; 3]> {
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
    let stream_fingerprint = leaf(
        "stream",
        vec![network.stream.to_string()],
        vec![ServerAuth, ClientAuth],
    )?;
    Ok([guard_fingerprint, session_fingerprint, stream_fingerprint])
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
}

impl Daemon {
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
        ensure!(
            self.child.try_wait()?.is_none(),
            "{} exited during startup",
            self.name
        );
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
    ensure!(status.is_success(), "Guard HTTP {status}");
    reply.json().await.context("decode Guard response")
}

pub(super) fn field<'a>(value: &'a Value, name: &str) -> &'a str {
    value[name]
        .as_str()
        .unwrap_or_else(|| panic!("missing {name}"))
}
