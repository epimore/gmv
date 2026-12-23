use std::{collections::BTreeMap, path::PathBuf, time::Duration};

use base::{
    net::{
        local_stream::{LocalStreamConfig, ManagedLocalStream, ManagedLocalStreamListener},
        transport::TransportResult,
    },
    serde::Deserialize,
    utils::rt::GlobalRuntime,
};
use base_rpc::{RpcChannelConfig, TlsFileConfig, connect_channel, load_client_tls_from_files};
use gmv_protocol::stream::v1::frame_consumer_client::FrameConsumerClient;
use tonic::transport::Channel;

pub const MAX_VIDEO_MESSAGE: usize = 8 * 1024 * 1024 + 128 * 1024;

#[derive(Debug, Clone, Deserialize)]
#[serde(crate = "base::serde", deny_unknown_fields)]
pub struct Config {
    pub ca: PathBuf,
    pub certificate: PathBuf,
    pub private_key: PathBuf,
    pub streams: BTreeMap<String, String>,
    #[serde(default)]
    pub local_streams: BTreeMap<String, LocalConfig>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(crate = "base::serde", deny_unknown_fields)]
pub struct LocalConfig {
    #[cfg(unix)]
    pub socket_root: PathBuf,
    #[cfg(unix)]
    pub socket_path: PathBuf,
    #[cfg(windows)]
    pub namespace: String,
    #[cfg(windows)]
    pub name: String,
}

impl LocalConfig {
    fn transport_config(&self) -> LocalStreamConfig {
        #[cfg(unix)]
        let mut config = LocalStreamConfig::new(&self.socket_root, &self.socket_path);
        #[cfg(windows)]
        let mut config = LocalStreamConfig::new(&self.namespace, &self.name);
        config.max_message_size = MAX_VIDEO_MESSAGE;
        config.queue_size = 1;
        config
    }

    pub async fn bind(&self) -> TransportResult<ManagedLocalStreamListener> {
        ManagedLocalStreamListener::bind(self.transport_config()).await
    }

    pub async fn connect(&self, runtime: &GlobalRuntime) -> TransportResult<ManagedLocalStream> {
        ManagedLocalStream::connect(self.transport_config(), runtime, "avai-local-video").await
    }
}

#[derive(Clone)]
pub struct FrameTransport {
    peers: BTreeMap<String, RpcChannelConfig>,
    local: BTreeMap<String, LocalConfig>,
}

impl FrameTransport {
    pub fn from_config(config: &Config) -> Result<Self, &'static str> {
        if config.streams.is_empty() {
            return Err("frame transport requires at least one trusted Stream peer");
        }
        let tls = load_client_tls_from_files(&TlsFileConfig {
            ca_certificate_path: Some(config.ca.clone()),
            client_certificate_path: Some(config.certificate.clone()),
            client_private_key_path: Some(config.private_key.clone()),
            ..TlsFileConfig::default()
        })
        .map_err(|_| "cannot load frame transport TLS configuration")?;
        let mut peers = BTreeMap::new();
        for (node, origin) in &config.streams {
            let uri: tonic::codegen::http::Uri = origin
                .parse()
                .map_err(|_| "invalid frame transport HTTPS origin")?;
            if node.is_empty()
                || uri.scheme_str() != Some("https")
                || uri.host().is_none()
                || uri.path() != "/"
                || uri.query().is_some()
                || uri
                    .authority()
                    .is_some_and(|authority| authority.as_str().contains('@'))
            {
                return Err("frame transport requires a trusted HTTPS origin");
            }
            let mut channel = RpcChannelConfig::new(origin.as_str());
            channel.tls = Some(tls.clone());
            channel.connect_timeout = Duration::from_secs(3);
            peers.insert(node.clone(), channel);
        }
        if config
            .local_streams
            .keys()
            .any(|node| !peers.contains_key(node))
        {
            return Err("local frame transport requires a matching authenticated RPC peer");
        }
        Ok(Self {
            peers,
            local: config.local_streams.clone(),
        })
    }

    pub fn local(&self, stream: &str) -> Option<&LocalConfig> {
        self.local.get(stream)
    }

    pub async fn connect(
        &self,
        stream: &str,
    ) -> Result<FrameConsumerClient<Channel>, tonic::Status> {
        let config = self
            .peers
            .get(stream)
            .ok_or_else(|| tonic::Status::permission_denied("untrusted_frame_transport_peer"))?;
        let channel = connect_channel(config)
            .await
            .map_err(|_| tonic::Status::unavailable("frame_transport_unavailable"))?;
        Ok(FrameConsumerClient::new(channel).max_decoding_message_size(MAX_VIDEO_MESSAGE))
    }
}
