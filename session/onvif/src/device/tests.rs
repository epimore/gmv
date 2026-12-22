use std::fmt::Write as _;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::post;

use super::*;
use crate::credentials::AuthMode;

#[derive(Clone, Copy)]
enum Mode {
    Media1,
    Media2,
    UnsupportedMedia2,
    DeniedMedia2,
    ForeignMedia2,
    Redirect,
}

#[derive(Clone)]
struct Fixture {
    base: String,
    mode: Mode,
    auth: AuthMode,
    calls: Arc<Mutex<Vec<(String, bool, bool)>>>,
}

impl Fixture {
    async fn run(mode: Mode, auth: AuthMode) -> (Self, base::tokio::task::JoinHandle<()>) {
        let listener = base::tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap();
        let fixture = Self {
            base: format!("http://{}", listener.local_addr().unwrap()),
            mode,
            auth,
            calls: Arc::default(),
        };
        let app = Router::new()
            .fallback(post(soap))
            .with_state(fixture.clone());
        let server = base::tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (fixture, server)
    }

    async fn inspect(&self) -> Result<Inventory, Status> {
        let policy = Policy {
            networks: vec!["127.0.0.1/32".parse().unwrap()],
            device_ca: None,
        };
        let endpoint = policy
            .device_address(&format!("{}/device", self.base))
            .unwrap();
        let credential = Credential {
            username: "test-camera-account".to_owned().into(),
            password: "fixture-only".to_owned().into(),
            device_ips: vec!["127.0.0.1".parse().unwrap()],
            authentication: self.auth,
        };
        inspect(&policy, &endpoint, &credential).await
    }
}

async fn soap(
    State(fixture): State<Fixture>,
    headers: HeaderMap,
    payload: String,
) -> impl IntoResponse {
    let action = headers[header::CONTENT_TYPE]
        .to_str()
        .unwrap()
        .split("action=\"")
        .nth(1)
        .unwrap()
        .trim_end_matches('"');
    let action_name = action.rsplit('/').next().unwrap();
    let media2 = action.contains("/ver20/");
    let has_ws = payload.contains("UsernameToken") && payload.contains("PasswordDigest");
    let has_digest = headers
        .get(header::AUTHORIZATION)
        .is_some_and(|value| value.to_str().unwrap().starts_with("Digest "));
    fixture
        .calls
        .lock()
        .unwrap()
        .push((action.to_owned(), has_ws, has_digest));
    let ok = StatusCode::OK;
    if action_name == "GetSystemDateAndTime" {
        let now = time::OffsetDateTime::now_utc();
        return reply(ok, &format!("<GetSystemDateAndTimeResponse><SystemDateAndTime><UTCDateTime><Time><Hour>{}</Hour><Minute>{}</Minute><Second>{}</Second></Time><Date><Year>{}</Year><Month>{}</Month><Day>{}</Day></Date></UTCDateTime></SystemDateAndTime></GetSystemDateAndTimeResponse>",
            now.hour(), now.minute(), now.second(), now.year(), u8::from(now.month()), now.day()))
            .into_response();
    }
    match fixture.auth {
        AuthMode::Digest if !has_digest => {
            return (StatusCode::UNAUTHORIZED, [(header::WWW_AUTHENTICATE,
                r#"Digest realm="fixture", nonce="fixture-nonce", algorithm=SHA-256, qop="auth""#)], "").into_response();
        }
        AuthMode::WsSecurity if !has_ws => return fault("NotAuthorized").into_response(),
        _ => {}
    }
    let base = &fixture.base;
    let content = match action_name {
        "GetDeviceInformation" if matches!(fixture.mode, Mode::Redirect) => {
            return (StatusCode::TEMPORARY_REDIRECT, [(header::LOCATION, format!("{base}/redirected"))], "").into_response();
        }
        "GetDeviceInformation" => "<GetDeviceInformationResponse><Manufacturer>Fixture</Manufacturer><Model>NVR</Model><SerialNumber>NVR-001</SerialNumber><FirmwareVersion>1.0</FirmwareVersion></GetDeviceInformationResponse>".to_owned(),
        "GetServices" => {
            let mut services = format!("<Service><Namespace>{MEDIA1}</Namespace><XAddr>{base}/media1</XAddr></Service>");
            if !matches!(fixture.mode, Mode::Media1) {
                let address = if matches!(fixture.mode, Mode::ForeignMedia2) {
                    "http://192.0.2.10/media2".to_owned()
                } else {
                    format!("{base}/media2")
                };
                write!(services, "<Service><Namespace>{MEDIA2}</Namespace><XAddr>{address}</XAddr></Service>").unwrap();
            }
            format!("<GetServicesResponse>{services}</GetServicesResponse>")
        }
        "GetProfiles" if media2 && matches!(fixture.mode, Mode::UnsupportedMedia2) => return fault("ActionNotSupported").into_response(),
        "GetProfiles" if media2 && matches!(fixture.mode, Mode::DeniedMedia2) => return fault("NotAuthorized").into_response(),
        "GetProfiles" => {
            let profiles = [("main2", "C2", "S2"), ("sub1", "C1b", "S1"), ("main1", "C1", "S1")].into_iter()
                .map(|(token, cfg, source)| {
                    if media2 {
                        assert!(payload.contains("<tr2:Type>All</tr2:Type>"));
                        format!(r#"<Profiles token="{token}"><Name>{token}</Name><Configurations><VideoSource token="{cfg}"><SourceToken>{source}</SourceToken></VideoSource><VideoEncoder token="E1"/></Configurations></Profiles>"#)
                    } else {
                        format!(r#"<Profiles token="{token}"><Name>{token}</Name><VideoSourceConfiguration token="{cfg}"><SourceToken>{source}</SourceToken></VideoSourceConfiguration><VideoEncoderConfiguration token="E1"/></Profiles>"#)
                    }
                }).collect::<String>();
            format!("<GetProfilesResponse>{profiles}</GetProfilesResponse>")
        }
        "GetVideoSourceConfigurations" => r#"<GetVideoSourceConfigurationsResponse><Configurations token="C1"><SourceToken>S1</SourceToken></Configurations><Configurations token="C1b"><SourceToken>S1</SourceToken></Configurations><Configurations token="C2"><SourceToken>S2</SourceToken></Configurations></GetVideoSourceConfigurationsResponse>"#.to_owned(),
        "GetVideoEncoderConfigurations" => {
            let encoding = if media2 { "H265" } else { "H264" };
            format!(r#"<GetVideoEncoderConfigurationsResponse><Configurations token="E1"><Encoding>{encoding}</Encoding><Resolution><Width>1280</Width><Height>720</Height></Resolution><RateControl><FrameRateLimit>25</FrameRateLimit><EncodingInterval>1</EncodingInterval><BitrateLimit>1024</BitrateLimit></RateControl></Configurations></GetVideoEncoderConfigurationsResponse>"#)
        }
        _ => return fault("ActionNotSupported").into_response(),
    };
    reply(ok, &content).into_response()
}

fn reply(status: StatusCode, content: &str) -> (StatusCode, String) {
    (
        status,
        format!(
            "<s:Envelope xmlns:s=\"http://www.w3.org/2003/05/soap-envelope\"><s:Body>{content}</s:Body></s:Envelope>"
        ),
    )
}

fn fault(subcode: &str) -> (StatusCode, String) {
    reply(
        StatusCode::INTERNAL_SERVER_ERROR,
        &format!(
            "<s:Fault><s:Code><s:Value>s:Sender</s:Value><s:Subcode><s:Value>ter:{subcode}</s:Value></s:Subcode></s:Code><s:Reason><s:Text>fixture refused</s:Text></s:Reason></s:Fault>"
        ),
    )
}

#[tokio::test]
async fn maps_media1_and_prefers_media2_with_distinct_authentication() {
    for (mode, auth, version, encoding) in [
        (Mode::Media1, AuthMode::Digest, MediaVersion::Media1, "H264"),
        (
            Mode::Media2,
            AuthMode::WsSecurity,
            MediaVersion::Media2,
            "H265",
        ),
        (
            Mode::UnsupportedMedia2,
            AuthMode::WsSecurity,
            MediaVersion::Media1,
            "H264",
        ),
    ] {
        let (fixture, server) = Fixture::run(mode, auth).await;
        let inventory = fixture.inspect().await.unwrap();
        assert_eq!(inventory.media_version, version);
        assert_eq!(
            inventory
                .channels
                .iter()
                .map(|c| c.channel_id.as_str())
                .collect::<Vec<_>>(),
            ["S1", "S2"]
        );
        assert_eq!(
            inventory.channels[0]
                .profiles
                .iter()
                .map(|p| p.profile_id.as_str())
                .collect::<Vec<_>>(),
            ["main1", "sub1"]
        );
        assert_eq!(inventory.channels[0].profiles[0].encoding, encoding);
        assert_eq!(inventory.channels[0].profiles[0].bitrate_kbps, Some(1024));
        let calls = fixture.calls.lock().unwrap();
        assert!(!calls.iter().any(|(_, ws, digest)| *ws && *digest));
        assert!(calls.iter().any(
            |(action, ws, digest)| action.ends_with("/GetDeviceInformation")
                && *ws == matches!(auth, AuthMode::WsSecurity)
                && *digest == matches!(auth, AuthMode::Digest)
        ));
        assert_eq!(
            calls
                .iter()
                .any(|(action, _, _)| action.contains("/ver10/media/wsdl/GetProfiles")),
            version == MediaVersion::Media1
        );
        server.abort();
    }
}

#[tokio::test]
async fn denies_fallback_and_redirect_on_unsafe_or_unauthorized_responses() {
    for (mode, expected) in [
        (Mode::DeniedMedia2, tonic::Code::FailedPrecondition),
        (Mode::ForeignMedia2, tonic::Code::PermissionDenied),
        (Mode::Redirect, tonic::Code::FailedPrecondition),
    ] {
        let (fixture, server) = Fixture::run(mode, AuthMode::WsSecurity).await;
        assert_eq!(fixture.inspect().await.err().unwrap().code(), expected);
        let calls = fixture.calls.lock().unwrap();
        assert!(
            !calls
                .iter()
                .any(|(action, _, _)| action.contains("/ver10/media/wsdl/GetProfiles"))
        );
        assert_eq!(
            calls
                .iter()
                .filter(|(action, _, _)| action.ends_with("/GetDeviceInformation"))
                .count(),
            1
        );
        server.abort();
    }
}

#[test]
fn scoped_targets_reject_userinfo_hostnames_and_https_downgrade() {
    let policy = Policy {
        networks: vec!["192.0.2.0/24".parse().unwrap()],
        device_ca: None,
    };
    for address in [
        "http://localhost/device",
        "http://user:secret@192.0.2.1/device",
        "http://192.0.2.1:0/device",
        "http://192.0.2.1/device?key=redacted",
        "http://203.0.113.1/device",
    ] {
        assert!(policy.device_address(address).is_err());
    }
    let device = policy.device_address("https://192.0.2.1/device").unwrap();
    assert!(
        policy
            .media_service(&device, "http://192.0.2.1/media")
            .is_err()
    );
    assert!(
        policy
            .media_service(&device, "https://192.0.2.2/media")
            .is_err()
    );
}

#[test]
fn track_target_stays_within_the_exact_granted_presentation() {
    let permitted = Url::parse("rtsp://192.0.2.1:554/nvr/channel1?profile=main").unwrap();
    assert_eq!(
        track_target(&permitted, "", "trackID=1").unwrap().as_str(),
        "rtsp://192.0.2.1:554/nvr/channel1/trackID=1?profile=main"
    );
    for control in [
        "../channel2/trackID=1",
        "/nvr/channel10/trackID=1",
        "rtsp://192.0.2.2/nvr/channel1/trackID=1",
        "trackID=1?profile=sub",
        "track%252F001",
        "a/b",
        "rtsp://camera/nvr/channel1/trackID=1",
    ] {
        assert_eq!(
            track_target(&permitted, "", control).unwrap_err().code(),
            tonic::Code::PermissionDenied
        );
    }
    assert_eq!(
        track_target(
            &permitted,
            "rtsp://192.0.2.1:554/nvr/channel2/",
            "trackID=1"
        )
        .unwrap_err()
        .code(),
        tonic::Code::PermissionDenied
    );
}
