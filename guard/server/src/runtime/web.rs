use std::net::{SocketAddr, TcpListener as StdTcpListener};
use std::path::PathBuf;
use std::time::Duration;

use crate::api::v2::http::HttpState;
use crate::app_config::GuardAppConfig;
use crate::auth::AuthState;
use crate::core::{GuardError, GuardResult};
use crate::mqttc::MqttPublisher;
use crate::runtime::application_router;
use crate::runtime::event_forwarder::EventForwarder;
use crate::runtime::node_rpc::NodeControlHub;
use base::tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
pub struct WebTlsConfig {
    pub certificate_path: PathBuf,
    pub private_key_path: PathBuf,
}

#[derive(Debug, Clone)]
pub struct WebServerConfig {
    pub bind_addr: SocketAddr,
    pub allowed_origins: Vec<String>,
    pub ui_dist_dir: PathBuf,
    pub onvif_catalog: Option<crate::api::v2::http::onvif::OnvifCatalogConfig>,
    pub(crate) rtc: Option<crate::api::v2::http::rtc::Dispatch>,
    pub analysis: Option<gmv_nodec::frame_transport::Config>,
    pub tls: Option<WebTlsConfig>,
    pub media_https_http2_verified: bool,
    pub session_cookie_secure: bool,
    pub session_ttl: Duration,
    pub login_window: Duration,
    pub max_failed_attempts: usize,
    pub local_admin_username: String,
    pub local_admin_login_only: bool,
}

impl WebServerConfig {
    pub fn from_app(config: &GuardAppConfig) -> GuardResult<Self> {
        config.validate()?;
        let http = &config.http;
        let result = Self {
            bind_addr: http.bind_addr,
            allowed_origins: http.origins(),
            ui_dist_dir: http.ui_dist_dir.clone(),
            onvif_catalog: http.onvif_catalog.clone(),
            rtc: http.rtc.as_ref().map(|cfg| cfg.dispatch()).transpose()?,
            analysis: http.analysis.clone(),
            tls: http.tls.enabled.then(|| WebTlsConfig {
                certificate_path: http.tls.certificate_path.clone(),
                private_key_path: http.tls.private_key_path.clone(),
            }),
            media_https_http2_verified: http.media_https_http2_verified,
            session_cookie_secure: http.session_cookie_secure(),
            session_ttl: Duration::from_secs(http.session_ttl_sec),
            login_window: Duration::from_secs(http.login_window_sec),
            max_failed_attempts: http.max_failed_attempts,
            local_admin_username: config.bootstrap.admin.credentials.username.clone(),
            local_admin_login_only: config.bootstrap.admin.credentials.local_login_only,
        };
        result.validate()?;
        Ok(result)
    }

    pub fn validate(&self) -> GuardResult<()> {
        if let Some(onvif) = &self.onvif_catalog {
            onvif.validate()?;
        }
        if self.allowed_origins.is_empty() {
            return Err(GuardError::InvalidConfig(
                "guard.http.origins must not be empty".to_string(),
            ));
        }
        for origin in &self.allowed_origins {
            if origin.parse::<axum::http::HeaderValue>().is_err() {
                return Err(GuardError::InvalidConfig(format!(
                    "guard.http.origins contains an invalid Origin: {origin}"
                )));
            }
        }
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn serve(
    config: WebServerConfig,
    listener: StdTcpListener,
    api: crate::api::v2::ApiV2,
    auth: AuthState,
    outbox: crate::outbox::OutboxRepository,
    user_repository: crate::store::persistent::UserRepository,
    integration_repository: crate::store::persistent::IntegrationRepository,
    command_repository: crate::store::persistent::CommandRepository,
    integration_secrets: Option<crate::integration::secret::IntegrationSecretManager>,
    event_forwarder: Option<EventForwarder>,
    node_control: NodeControlHub,
    mqtt_publisher: MqttPublisher,
    drain: gmv_nodec::component_management::RequestDrain,
    cancel: CancellationToken,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    config.validate()?;
    base::log::debug!(
        "guard http service inbound: bind_addr={}, tls={}",
        config.bind_addr,
        config.tls.is_some()
    );
    let app = application_router(
        HttpState {
            api,
            auth,
            outbox,
            users: Some(user_repository),
            integrations: Some(integration_repository),
            commands: Some(command_repository),
            integration_secrets,
            integration_nonces: crate::integration::hmac::HmacNonceCache::new(300_000, 10_000)?,
            event_forwarder,
            node_control,
            media_https_http2_verified: config.media_https_http2_verified,
        },
        config.ui_dist_dir.clone(),
    )
    .layer(axum::Extension(mqtt_publisher));
    let app = if let Some(onvif) = &config.onvif_catalog {
        let app = app.layer(axum::Extension(onvif.layer_state()?));
        if onvif.media_origins.is_empty() {
            app
        } else {
            let origins = onvif.media_origins.join(" ");
            let policy = format!(
                "default-src 'self'; script-src 'self'; worker-src 'self' blob:; style-src 'self' 'unsafe-inline'; img-src 'self' data:; media-src 'self' blob: {origins}; connect-src 'self' {origins}; object-src 'none'; base-uri 'none'; frame-ancestors 'none'"
            );
            app.layer(tower_http::set_header::SetResponseHeaderLayer::overriding(
                axum::http::header::CONTENT_SECURITY_POLICY,
                axum::http::HeaderValue::from_str(&policy)?,
            ))
        }
    } else {
        app
    };
    let app = if let Some(rtc) = &config.rtc {
        app.layer(axum::Extension(rtc.clone()))
    } else {
        app
    };
    let app = if let Some(analysis) = &config.analysis {
        let catalog = config
            .onvif_catalog
            .as_ref()
            .map(|config| config.layer_state())
            .transpose()?;
        app.layer(axum::Extension(
            crate::api::v2::control::VideoDispatch::new(analysis, catalog)?,
        ))
    } else {
        app
    };
    let app = app.layer(drain);
    listener.set_nonblocking(true)?;
    let handle = axum_server::Handle::new();
    let shutdown = handle.clone();
    base::tokio::spawn(async move {
        cancel.cancelled().await;
        shutdown.graceful_shutdown(None);
    });
    if let Some(tls) = config.tls {
        let rustls = axum_server::tls_rustls::RustlsConfig::from_pem_file(
            tls.certificate_path,
            tls.private_key_path,
        )
        .await?;
        axum_server::from_tcp_rustls(listener, rustls)?
            .handle(handle)
            .serve(app.into_make_service_with_connect_info::<SocketAddr>())
            .await?;
    } else {
        axum_server::from_tcp(listener)?
            .handle(handle)
            .serve(app.into_make_service_with_connect_info::<SocketAddr>())
            .await?;
    }
    base::log::debug!(
        "guard http service outbound: bind_addr={}",
        config.bind_addr
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(bind_addr: &str, tls: bool) -> WebServerConfig {
        WebServerConfig {
            bind_addr: bind_addr.parse().unwrap(),
            allowed_origins: vec!["http://127.0.0.1:8080".to_string()],
            ui_dist_dir: PathBuf::from("guard/ui/dist"),
            onvif_catalog: None,
            rtc: None,
            analysis: None,
            tls: tls.then(|| WebTlsConfig {
                certificate_path: PathBuf::from("server.pem"),
                private_key_path: PathBuf::from("server-key.pem"),
            }),
            media_https_http2_verified: false,
            session_cookie_secure: tls,
            session_ttl: Duration::from_secs(3600),
            login_window: Duration::from_secs(60),
            max_failed_attempts: 5,
            local_admin_username: "admin".to_string(),
            local_admin_login_only: true,
        }
    }

    #[test]
    fn accepts_plain_http_on_non_loopback_bind() {
        config("0.0.0.0:8080", false).validate().unwrap();
        config("127.0.0.1:8080", false).validate().unwrap();
    }

    #[test]
    fn accepts_tls_on_non_loopback_bind() {
        config("0.0.0.0:8443", true).validate().unwrap();
    }

    #[test]
    fn rejects_empty_origins() {
        let mut config = config("127.0.0.1:8080", false);
        config.allowed_origins.clear();
        assert!(config.validate().is_err());
    }
}
