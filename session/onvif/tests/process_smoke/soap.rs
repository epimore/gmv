use anyhow::{Context, Result};
use axum::{
    Router,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    routing::post,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use roxmltree::{Document, Node};
use sha1::{Digest, Sha1};
use socket2::{Domain, Protocol, Socket, Type};
use std::{
    fmt::Write as _,
    net::{Ipv4Addr, SocketAddrV4},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use subtle::ConstantTimeEq;
use tokio::{
    net::{TcpListener, UdpSocket},
    sync::Notify,
    task::JoinHandle,
};

const MEDIA1: &str = "http://www.onvif.org/ver10/media/wsdl";
const MEDIA2: &str = "http://www.onvif.org/ver20/media/wsdl";

pub(super) struct Profile {
    pub id: u8,
    pub source: u8,
    pub codec: &'static str,
    pub uri: String,
}

#[derive(Clone)]
struct Device {
    origin: String,
    password: String,
    media2: bool,
    available: Arc<AtomicBool>,
    profiles: Arc<Mutex<Vec<Profile>>>,
    stream_uri_blocked: Arc<AtomicBool>,
    stream_uri_entered: Arc<Notify>,
    stream_uri_resume: Arc<Notify>,
}

pub(super) struct Soap {
    device: Device,
    pub address: String,
    task: JoinHandle<()>,
}

impl Soap {
    pub async fn start(
        host: Ipv4Addr,
        password: &str,
        media2: bool,
        profiles: Vec<Profile>,
    ) -> Result<Self> {
        let listener = TcpListener::bind((host, 0)).await?;
        let origin = format!("http://{}", listener.local_addr()?);
        let device = Device {
            origin: origin.clone(),
            password: password.to_owned(),
            media2,
            available: Arc::new(AtomicBool::new(true)),
            profiles: Arc::new(Mutex::new(profiles)),
            stream_uri_blocked: Arc::new(AtomicBool::new(false)),
            stream_uri_entered: Arc::new(Notify::new()),
            stream_uri_resume: Arc::new(Notify::new()),
        };
        let app = Router::new()
            .fallback(post(soap))
            .with_state(device.clone());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Ok(Self {
            device,
            address: format!("{origin}/onvif/device"),
            task,
        })
    }

    pub fn set_available(&self, available: bool) {
        self.device.available.store(available, Ordering::Relaxed);
    }

    pub fn block_stream_uri(&self) {
        self.device
            .stream_uri_blocked
            .store(true, Ordering::Relaxed);
    }

    pub async fn stream_uri_entered(&self) {
        self.device.stream_uri_entered.notified().await;
    }

    pub fn resume_stream_uri(&self) {
        self.device
            .stream_uri_blocked
            .store(false, Ordering::Relaxed);
        self.device.stream_uri_resume.notify_one();
    }

    pub fn reverse_profiles(&self) {
        self.device.profiles.lock().unwrap().reverse();
    }

    pub fn set_encoding(&self, id: u8, codec: &'static str) {
        self.device
            .profiles
            .lock()
            .unwrap()
            .iter_mut()
            .find(|p| p.id == id)
            .unwrap()
            .codec = codec;
    }

    pub fn remove_profile(&self, id: u8) {
        self.device
            .profiles
            .lock()
            .unwrap()
            .retain(|profile| profile.id != id);
    }

    pub fn move_profiles(&self, source: u8) {
        for profile in self.device.profiles.lock().unwrap().iter_mut() {
            profile.source = source;
        }
    }

    pub fn discovery(&self) -> Result<Discovery> {
        Discovery::start(self.address.clone())
    }
}

impl Drop for Soap {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn child_text<'a>(node: Node<'a, '_>, name: &str) -> Option<&'a str> {
    node.children()
        .find(|child| child.has_tag_name(name))
        .and_then(|child| child.text())
}

fn ws_authenticated(doc: &Document<'_>, password: &str) -> bool {
    let Some(token) = doc
        .descendants()
        .find(|node| node.has_tag_name("UsernameToken"))
    else {
        return false;
    };
    let Some((nonce, created, expected)) = child_text(token, "Nonce")
        .and_then(|nonce| STANDARD.decode(nonce).ok())
        .zip(child_text(token, "Created"))
        .zip(child_text(token, "Password"))
        .map(|((nonce, created), expected)| (nonce, created, expected))
    else {
        return false;
    };
    let digest = Sha1::new()
        .chain_update(nonce)
        .chain_update(created)
        .chain_update(password)
        .finalize();
    child_text(token, "Username") == Some("fixture")
        && STANDARD
            .encode(digest)
            .as_bytes()
            .ct_eq(expected.as_bytes())
            .into()
}

async fn soap(
    State(device): State<Device>,
    headers: HeaderMap,
    body: String,
) -> Result<([(header::HeaderName, &'static str); 1], String), StatusCode> {
    if !device.available.load(Ordering::Relaxed) {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    let action = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split_once("action=\""))
        .and_then(|(_, value)| value.split('"').next())
        .and_then(|value| value.rsplit('/').next())
        .ok_or(StatusCode::BAD_REQUEST)?;
    let doc = Document::parse(&body).map_err(|_| StatusCode::BAD_REQUEST)?;
    if action != "GetSystemDateAndTime"
        && (headers.contains_key(header::AUTHORIZATION)
            || !ws_authenticated(&doc, &device.password))
    {
        return Err(StatusCode::FORBIDDEN);
    }
    if action == "GetStreamUri" && device.stream_uri_blocked.load(Ordering::Relaxed) {
        device.stream_uri_entered.notify_one();
        device.stream_uri_resume.notified().await;
    }
    let names = if device.media2 { MEDIA2 } else { MEDIA1 };
    let profiles = device.profiles.lock().unwrap();
    let response = match action {
        "GetSystemDateAndTime" => {
            let now = time::OffsetDateTime::now_utc();
            format!("<SystemDateAndTime><UTCDateTime><Time><Hour>{}</Hour><Minute>{}</Minute><Second>{}</Second></Time><Date><Year>{}</Year><Month>{}</Month><Day>{}</Day></Date></UTCDateTime></SystemDateAndTime>",
                now.hour(), now.minute(), now.second(), now.year(), u8::from(now.month()), now.day())
        }
        "GetDeviceInformation" => format!("<Manufacturer>Fixture</Manufacturer><Model>IPC</Model><FirmwareVersion>1</FirmwareVersion><SerialNumber>{}</SerialNumber>", device.origin),
        "GetServices" => format!("<Service><Namespace>{names}</Namespace><XAddr>{}/media</XAddr></Service>", device.origin),
        "GetProfiles" => {
            let mut result = String::new();
            for &Profile { id, source, .. } in profiles.iter() {
                if device.media2 {
                    write!(result, r#"<Profiles token="profile-{id}"><Name>Video-{id}</Name><Configurations><VideoSource token="source-config-{id}"><SourceToken>sensor-{source}</SourceToken></VideoSource><VideoEncoder token="encoder-{id}"/></Configurations></Profiles>"#).unwrap();
                } else {
                    write!(result, r#"<Profiles token="profile-{id}"><Name>Video-{id}</Name><VideoSourceConfiguration token="source-config-{id}"><SourceToken>sensor-{source}</SourceToken></VideoSourceConfiguration><VideoEncoderConfiguration token="encoder-{id}"/></Profiles>"#).unwrap();
                }
            }
            result
        }
        "GetVideoSourceConfigurations" => profiles.iter().fold(String::new(), |mut response, profile| {
            write!(response, r#"<Configurations token="source-config-{}"><SourceToken>sensor-{}</SourceToken></Configurations>"#, profile.id, profile.source).unwrap();
            response
        }),
        "GetVideoEncoderConfigurations" => profiles.iter().fold(String::new(), |mut response, profile| {
            write!(response, r#"<Configurations token="encoder-{}"><Encoding>{}</Encoding><Resolution><Width>192</Width><Height>128</Height></Resolution></Configurations>"#, profile.id, profile.codec).unwrap();
            response
        }),
        "GetStreamUri" => {
            let profile = doc.descendants().find(|node| node.has_tag_name("ProfileToken"))
                .and_then(|node| node.text()).ok_or(StatusCode::BAD_REQUEST)?;
            let protocol = doc.descendants().find(|node| node.has_tag_name("Protocol")).and_then(|node| node.text());
            let unicast = doc.descendants().any(|node| node.has_tag_name("Stream") && node.text() == Some("RTP-Unicast"));
            if protocol != Some("RTSP") || (!device.media2 && !unicast) {
                return Err(StatusCode::BAD_REQUEST);
            }
            let uri = &profiles.iter().find(|p| format!("profile-{}", p.id) == profile)
                .ok_or(StatusCode::NOT_FOUND)?.uri;
            if device.media2 {
                format!("<Uri>{uri}</Uri>")
            } else {
                format!("<MediaUri><Uri>{uri}</Uri></MediaUri>")
            }
        }
        _ => return Err(StatusCode::NOT_IMPLEMENTED),
    };
    Ok((
        [(header::CONTENT_TYPE, "application/soap+xml")],
        format!(
            "<s:Envelope xmlns:s=\"http://www.w3.org/2003/05/soap-envelope\"><s:Body><{action}Response>{response}</{action}Response></s:Body></s:Envelope>"
        ),
    ))
}

pub(super) struct Discovery(JoinHandle<()>);

impl Discovery {
    fn start(address: String) -> Result<Self> {
        let multicast = Ipv4Addr::new(239, 255, 255, 250);
        let loopback = Ipv4Addr::LOCALHOST;
        let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
        socket.set_reuse_address(true)?;
        socket.bind(&SocketAddrV4::new(multicast, 3702).into())?;
        socket.join_multicast_v4(&multicast, &loopback)?;
        socket.set_nonblocking(true)?;
        let receiver = UdpSocket::from_std(socket.into())?;
        Ok(Self(tokio::spawn(async move {
            let mut buffer = [0_u8; 16_384];
            while let Ok((len, peer)) = receiver.recv_from(&mut buffer).await {
                if peer.ip() != loopback {
                    continue;
                }
                let Ok(reply) = probe_reply(&buffer[..len], &address) else {
                    continue;
                };
                receiver.send_to(reply.as_bytes(), peer).await.unwrap();
            }
        })))
    }
}

impl Drop for Discovery {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn probe_reply(packet: &[u8], address: &str) -> Result<String> {
    let probe = Document::parse(std::str::from_utf8(packet)?)?;
    let id = probe
        .descendants()
        .find(|node| node.has_tag_name("MessageID"))
        .and_then(|node| node.text())
        .context("discovery MessageID")?;
    Ok(format!(
        r#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope" xmlns:a="http://schemas.xmlsoap.org/ws/2004/08/addressing" xmlns:d="http://schemas.xmlsoap.org/ws/2005/04/discovery"><s:Header><a:RelatesTo>{id}</a:RelatesTo></s:Header><s:Body><d:ProbeMatches><d:ProbeMatch><a:EndpointReference><a:Address>urn:uuid:37d382a4-0145-4c07-ba97-b25c499b5051</a:Address></a:EndpointReference><d:XAddrs>{address}</d:XAddrs></d:ProbeMatch></d:ProbeMatches></s:Body></s:Envelope>"#
    ))
}
