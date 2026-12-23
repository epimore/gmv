use std::collections::{BTreeMap, HashSet};
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use gmv_protocol::session::onvif::v1::{Channel, MediaVersion, Profile, SourceSelection};
use ipnet::IpNet;
use oxvif::client::AuthenticationMode;
use oxvif::soap::SoapError;
use oxvif::transport::{
    HttpTransport, HttpTransportOptions, SoapRequestOptions, Transport, TransportError,
};
use oxvif::{DeviceInfo, OnvifClient, OnvifError, OnvifService, VideoSourceConfiguration};
use tonic::Status;
use url::{Host, Url};

use crate::credentials::Credential;

#[cfg(test)]
mod tests;

const MEDIA1: &str = "http://www.onvif.org/ver10/media/wsdl";
const MEDIA2: &str = "http://www.onvif.org/ver20/media/wsdl";

#[derive(Clone)]
pub(crate) struct Policy {
    pub networks: Vec<IpNet>,
    pub device_ca: Option<Vec<u8>>,
}

impl Policy {
    pub fn device_address(&self, address: &str) -> Result<Url, Status> {
        let url = parse_address(address)?;
        if !matches!(url.scheme(), "http" | "https") || url.query().is_some() {
            return Err(Status::invalid_argument("invalid ONVIF service address"));
        }
        let address = match url.host() {
            Some(Host::Ipv4(ip)) => IpAddr::V4(ip),
            Some(Host::Ipv6(ip)) => IpAddr::V6(ip),
            _ => {
                return Err(Status::invalid_argument(
                    "ONVIF device address must use a literal IP",
                ));
            }
        };
        if address.is_unspecified()
            || address.is_multicast()
            || !self
                .networks
                .iter()
                .any(|network| network.contains(&address))
        {
            return Err(Status::permission_denied(
                "ONVIF address is outside the configured networks",
            ));
        }
        Ok(url)
    }

    fn media_service(&self, device: &Url, candidate: &str) -> Result<Url, Status> {
        let url = self.device_address(candidate)?;
        if url.host() != device.host() || (device.scheme() == "https" && url.scheme() != "https") {
            return Err(Status::permission_denied(
                "ONVIF service address changes the device or transport security",
            ));
        }
        Ok(url)
    }
}

fn parse_address(address: &str) -> Result<Url, Status> {
    if address.len() > 2048
        || address
            .bytes()
            .any(|byte| byte.is_ascii_control() || byte == b' ')
    {
        return Err(Status::invalid_argument("invalid ONVIF address"));
    }
    let url = Url::parse(address).map_err(|_| Status::invalid_argument("invalid ONVIF address"))?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || url.port() == Some(0)
    {
        return Err(Status::invalid_argument("invalid ONVIF address"));
    }
    Ok(url)
}

struct DirectTransport(HttpTransport);

#[tonic::async_trait]
impl Transport for DirectTransport {
    async fn soap_post(
        &self,
        url: &str,
        action: &str,
        body: String,
    ) -> Result<String, TransportError> {
        self.0
            .soap_post_with_options(url, action, body, SoapRequestOptions::default())
            .await
    }
}

pub(crate) struct Inventory {
    pub info: DeviceInfo,
    pub media_version: MediaVersion,
    pub channels: Vec<Channel>,
}

struct ProfileBinding {
    token: String,
    name: String,
    source_config: Option<String>,
    source: Option<String>,
    encoder_config: Option<String>,
}

pub(crate) async fn inspect(
    policy: &Policy,
    endpoint: &Url,
    credential: &Credential,
) -> Result<Inventory, Status> {
    inspect_catalog(policy, endpoint, credential)
        .await
        .map(|(_, _, inventory)| inventory)
}

async fn inspect_catalog(
    policy: &Policy,
    endpoint: &Url,
    credential: &Credential,
) -> Result<(OnvifClient, Url, Inventory), Status> {
    let build_transport = || {
        HttpTransport::from_options(HttpTransportOptions {
            timeout: Duration::from_secs(3),
            ..HttpTransportOptions::default()
        })
        .and_then(|transport| {
            if let Some(ca) = &policy.device_ca {
                transport.with_root_certificates_pem([ca])
            } else {
                Ok(transport)
            }
        })
        .map_err(|_| Status::internal("ONVIF HTTP transport configuration failed"))
    };
    let anonymous = OnvifClient::new(endpoint.as_str())
        .with_transport(Arc::new(DirectTransport(build_transport()?)));
    let transport = build_transport()?;
    let mode = match credential.authentication {
        crate::credentials::AuthMode::Digest => AuthenticationMode::Digest,
        crate::credentials::AuthMode::WsSecurity => AuthenticationMode::WsSecurity,
    };
    let transport = if mode.uses_digest() {
        transport.with_credentials(credential.username.as_str(), credential.password.as_str())
    } else {
        transport
    };
    let authenticated = OnvifClient::new(endpoint.as_str())
        .with_authentication_mode(mode)
        .with_credentials(credential.username.as_str(), credential.password.as_str())
        .with_transport(Arc::new(DirectTransport(transport)));
    let date = match anonymous.get_system_date_and_time().await {
        Ok(date) => date,
        Err(error) if authentication_required(&error) => authenticated
            .get_system_date_and_time()
            .await
            .map_err(device_status)?,
        Err(error) => return Err(device_status(error)),
    };
    let offset = date.utc_offset_secs();
    if date.utc_unix.is_none() || offset.unsigned_abs() > 86_400 {
        return Err(Status::failed_precondition("invalid ONVIF device time"));
    }
    let client = authenticated.with_utc_offset(offset);
    let info = client.get_device_info().await.map_err(device_status)?;
    verify_device_identity(&info)?;
    let services = match client.get_services().await {
        Ok(services) => services,
        Err(error) if unsupported(&error) => Vec::new(),
        Err(error) => return Err(device_status(error)),
    };
    if let Some(address) = service_address(&services, MEDIA2)? {
        let media = policy.media_service(endpoint, address)?;
        match media2(&client, &media).await {
            Ok(channels) => {
                return Ok((
                    client,
                    media,
                    Inventory {
                        info,
                        media_version: MediaVersion::Media2,
                        channels,
                    },
                ));
            }
            Err(error) if unsupported(&error) => {}
            Err(error) => return Err(device_status(error)),
        }
    }
    let address = if let Some(address) = service_address(&services, MEDIA1)? {
        address.to_owned()
    } else {
        client
            .get_capabilities()
            .await
            .map_err(device_status)?
            .media
            .url
            .ok_or_else(|| {
                Status::failed_precondition("ONVIF device has no supported media service")
            })?
    };
    let media = policy.media_service(endpoint, &address)?;
    let channels = media1(&client, &media).await.map_err(device_status)?;
    Ok((
        client,
        media,
        Inventory {
            info,
            media_version: MediaVersion::Media1,
            channels,
        },
    ))
}

fn verify_device_identity(info: &DeviceInfo) -> Result<(), Status> {
    if [&info.serial_number, &info.manufacturer, &info.model]
        .into_iter()
        .any(|part| part.trim().is_empty())
    {
        return Err(Status::failed_precondition(
            "ONVIF device has no stable physical identity",
        ));
    }
    Ok(())
}

pub(crate) fn selected_profile<'a>(
    channels: &'a [Channel],
    source: &SourceSelection,
) -> Option<&'a Profile> {
    channels
        .iter()
        .find(|channel| channel.channel_id == source.channel_id)?
        .profiles
        .iter()
        .find(|profile| profile.profile_id == source.profile_id)
}

pub(crate) async fn stream_uri(
    policy: &Policy,
    record: &crate::catalog::Record,
    credential: &Credential,
    source: &SourceSelection,
) -> Result<Url, Status> {
    let endpoint = policy.device_address(&record.address)?;
    let host = match endpoint.host() {
        Some(Host::Ipv4(address)) => IpAddr::V4(address),
        Some(Host::Ipv6(address)) => IpAddr::V6(address),
        _ => {
            return Err(Status::permission_denied(
                "ONVIF device must use a literal IP",
            ));
        }
    };
    if !credential.device_ips.contains(&host) {
        return Err(Status::permission_denied(
            "credential is not bound to the device address",
        ));
    }
    let (client, media, observed) = inspect_catalog(policy, &endpoint, credential).await?;
    record.verify_identity(&observed.info)?;
    let expected = selected_profile(&record.snapshot.channels, source);
    if observed.media_version as i32 != record.snapshot.media_version
        || expected.is_none()
        || selected_profile(&observed.channels, source) != expected
    {
        return Err(Status::failed_precondition(
            "ONVIF profile mapping changed; refresh the directory",
        ));
    }
    let address = match observed.media_version {
        MediaVersion::Media1 => {
            client
                .get_stream_uri(media.as_str(), &source.profile_id)
                .await
                .map_err(device_status)?
                .uri
        }
        MediaVersion::Media2 => client
            .get_stream_uri_media2(media.as_str(), &source.profile_id)
            .await
            .map_err(device_status)?,
        MediaVersion::Unspecified => {
            return Err(Status::failed_precondition(
                "ONVIF media service is unavailable",
            ));
        }
    };
    let uri = parse_address(&address)?;
    if uri.scheme() != "rtsp" || uri.host_str() != endpoint.host_str() || !safe_rtsp_path(&uri) {
        return Err(Status::permission_denied(
            "ONVIF media URI is outside the device profile scope",
        ));
    }
    Ok(uri)
}

pub(crate) fn safe_rtsp_path(uri: &Url) -> bool {
    let path = uri.path();
    !path.is_empty()
        && path != "/"
        && !path.contains("//")
        && !path.contains('%')
        && path
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"/-._~=:".contains(&byte))
}

pub(crate) fn track_target(aggregate: &Url, base: &str, control: &str) -> Result<Url, Status> {
    let denied = || Status::permission_denied("SDP video control is outside the granted profile");
    let root = aggregate.path().trim_end_matches('/');
    let mut reference = aggregate.clone();
    reference.set_path(&format!("{root}/"));
    if !base.is_empty() {
        let supplied = parse_address(base).map_err(|_| denied())?;
        if supplied.scheme() != aggregate.scheme()
            || supplied.host() != aggregate.host()
            || supplied.port().unwrap_or(554) != aggregate.port().unwrap_or(554)
            || supplied.path().trim_end_matches('/') != root
            || supplied.query() != aggregate.query()
        {
            return Err(denied());
        }
    }
    let mut track = reference.join(control).map_err(|_| denied())?;
    if track.query().is_none() {
        track.set_query(aggregate.query());
    }
    let suffix = track
        .path()
        .strip_prefix(root)
        .and_then(|path| path.strip_prefix('/'));
    if control.len() > 2048
        || track.scheme() != aggregate.scheme()
        || track.host() != aggregate.host()
        || track.port().unwrap_or(554) != aggregate.port().unwrap_or(554)
        || !track.username().is_empty()
        || track.password().is_some()
        || track.fragment().is_some()
        || track.query() != aggregate.query()
        || !safe_rtsp_path(&track)
        || !suffix.is_some_and(|value| !value.is_empty() && !value.contains('/'))
    {
        return Err(denied());
    }
    Ok(track)
}

fn service_address<'a>(
    services: &'a [OnvifService],
    namespace: &str,
) -> Result<Option<&'a str>, Status> {
    let mut addresses = services
        .iter()
        .filter(|entry| entry.namespace == namespace)
        .map(|entry| entry.url.as_str());
    let Some(first) = addresses.next() else {
        return Ok(None);
    };
    if addresses.any(|address| address != first) {
        return Err(Status::failed_precondition(
            "ambiguous ONVIF service address",
        ));
    }
    Ok(Some(first))
}

async fn media1(client: &OnvifClient, media: &Url) -> Result<Vec<Channel>, OnvifError> {
    let url = media.as_str();
    let profiles = client.get_profiles(url).await?;
    let sources = client.get_video_source_configurations(url).await?;
    let encoders = client
        .get_video_encoder_configurations(url)
        .await?
        .into_iter()
        .map(|item| {
            let (frame_rate, bitrate_kbps) = item.rate_control.map_or((None, None), |rate| {
                (
                    Some(f64::from(rate.frame_rate_limit)),
                    Some(rate.bitrate_limit),
                )
            });
            Profile {
                video_encoder_config_id: item.token,
                encoding: item.encoding.to_string(),
                width: item.resolution.width,
                height: item.resolution.height,
                frame_rate,
                bitrate_kbps,
                ..Profile::default()
            }
        });
    map_channels(
        profiles.into_iter().map(|p| ProfileBinding {
            token: p.token,
            name: p.name,
            source_config: p.video_source_config_token,
            source: p.video_source_token,
            encoder_config: p.video_encoder_token,
        }),
        sources,
        encoders,
    )
}

async fn media2(client: &OnvifClient, media: &Url) -> Result<Vec<Channel>, OnvifError> {
    let url = media.as_str();
    let profiles = client.get_profiles_media2(url).await?;
    let sources = client.get_video_source_configurations_media2(url).await?;
    let encoders = client
        .get_video_encoder_configurations_media2(url)
        .await?
        .into_iter()
        .map(|item| {
            let (frame_rate, bitrate_kbps) = item.rate_control.map_or((None, None), |rate| {
                (
                    Some(f64::from(rate.frame_rate_limit)),
                    Some(rate.bitrate_limit),
                )
            });
            Profile {
                video_encoder_config_id: item.token,
                encoding: item.encoding.to_string(),
                width: item.resolution.width,
                height: item.resolution.height,
                frame_rate,
                bitrate_kbps,
                ..Profile::default()
            }
        });
    map_channels(
        profiles.into_iter().map(|p| ProfileBinding {
            token: p.token,
            name: p.name,
            source_config: p.video_source_config_token,
            source: p.video_source_token,
            encoder_config: p.video_encoder_token,
        }),
        sources,
        encoders,
    )
}

fn map_channels(
    profiles: impl IntoIterator<Item = ProfileBinding>,
    sources: Vec<VideoSourceConfiguration>,
    encoders: impl IntoIterator<Item = Profile>,
) -> Result<Vec<Channel>, OnvifError> {
    let ambiguous =
        || OnvifError::InvalidArgument("ambiguous video source or encoder binding".to_owned());
    let mut source_configs = BTreeMap::new();
    for source in sources {
        if source.source_token.is_empty()
            || source_configs
                .insert(source.token, source.source_token)
                .is_some()
        {
            return Err(ambiguous());
        }
    }
    let mut encoder_configs = BTreeMap::new();
    for encoder in encoders {
        if encoder_configs
            .insert(encoder.video_encoder_config_id.clone(), encoder)
            .is_some()
        {
            return Err(ambiguous());
        }
    }
    let mut seen = HashSet::new();
    let mut channels: BTreeMap<String, Vec<Profile>> = BTreeMap::new();
    for p in profiles {
        if !seen.insert(p.token.clone()) {
            return Err(ambiguous());
        }
        let (source_config, encoder_config) = match (p.source_config, p.encoder_config) {
            (Some(source), Some(encoder)) => (source, encoder),
            (None, None) if p.source.is_none() => continue,
            _ => return Err(ambiguous()),
        };
        let source = source_configs.get(&source_config).ok_or_else(ambiguous)?;
        if p.source.as_ref().is_some_and(|value| value != source) {
            return Err(ambiguous());
        }
        let mut profile = encoder_configs
            .get(&encoder_config)
            .cloned()
            .ok_or_else(ambiguous)?;
        profile.profile_id = p.token;
        profile.name = p.name;
        profile.video_source_config_id = source_config;
        channels.entry(source.clone()).or_default().push(profile);
    }
    Ok(channels
        .into_iter()
        .map(|(channel_id, mut profiles)| {
            profiles.sort_unstable_by(|left, right| left.profile_id.cmp(&right.profile_id));
            Channel {
                channel_id,
                profiles,
            }
        })
        .collect())
}

fn authentication_required(error: &OnvifError) -> bool {
    matches!(
        error,
        OnvifError::Transport(TransportError::HttpStatus { status: 401, .. })
    ) || matches!(error, OnvifError::Soap(SoapError::Fault { subcode: Some(code), .. })
            if code.rsplit(':').next() == Some("NotAuthorized"))
}

fn unsupported(error: &OnvifError) -> bool {
    matches!(error, OnvifError::Soap(SoapError::Fault { subcode: Some(code), .. })
        if matches!(code.rsplit(':').next(), Some("ActionNotSupported" | "OptionalActionNotImplemented")))
}

fn device_status(error: OnvifError) -> Status {
    if authentication_required(&error) {
        return Status::failed_precondition("ONVIF device rejected the configured credential");
    }
    match error {
        OnvifError::Transport(TransportError::HttpStatus { status: 403, .. }) => {
            Status::permission_denied("ONVIF device denied the operation")
        }
        OnvifError::Transport(TransportError::Deadline) => {
            Status::deadline_exceeded("ONVIF device request timed out")
        }
        OnvifError::Transport(TransportError::Http(error)) if error.is_timeout() => {
            Status::deadline_exceeded("ONVIF device request timed out")
        }
        OnvifError::Transport(TransportError::Http(_)) => {
            Status::unavailable("ONVIF device connection or certificate verification failed")
        }
        OnvifError::InvalidArgument(_) => {
            Status::failed_precondition("ambiguous ONVIF video source or encoder mapping")
        }
        error if unsupported(&error) => {
            Status::unimplemented("ONVIF operation is unsupported by the device")
        }
        _ => Status::failed_precondition("invalid or unsuccessful ONVIF device response"),
    }
}
