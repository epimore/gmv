use base::tokio;
use base_rpc::{RpcChannelConfig, RpcClientTlsConfig, RpcServerConfig, RpcServerTlsConfig};
use gmv_protocol::session::onvif::v1::{
    onvif_catalog_client::OnvifCatalogClient, onvif_catalog_server::OnvifCatalogServer,
};
use rcgen::{
    BasicConstraints, Certificate, CertificateParams, ExtendedKeyUsagePurpose, IsCa, Issuer,
    KeyPair,
};

use super::*;

fn leaf(
    ca: &Issuer<'_, KeyPair>,
    name: &str,
    usage: ExtendedKeyUsagePurpose,
) -> (Certificate, KeyPair) {
    let mut params = CertificateParams::new(vec![name.to_owned()]).unwrap();
    params.extended_key_usages = vec![usage];
    let key = KeyPair::generate().unwrap();
    (params.signed_by(&key, ca).unwrap(), key)
}

#[tokio::test]
async fn catalog_rpc_requires_guard_certificate_and_current_instance() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = Catalog::open(&dir.path().join("catalog.db")).await.unwrap();
    let mut ca_params = CertificateParams::default();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca_key = KeyPair::generate().unwrap();
    let ca = ca_params.self_signed(&ca_key).unwrap();
    let issuer = Issuer::new(ca_params, ca_key);
    let (server, server_key) = leaf(&issuer, "localhost", ExtendedKeyUsagePurpose::ServerAuth);
    let (guard, guard_key) = leaf(&issuer, "guard", ExtendedKeyUsagePurpose::ClientAuth);
    let (other_node, other_key) = leaf(&issuer, "other-node", ExtendedKeyUsagePurpose::ClientAuth);
    let ca_pem = ca.pem().into_bytes();
    let rpc = CatalogRpc {
        catalog: catalog.clone(),
        policy: device::Policy {
            networks: Vec::new(),
            device_ca: None,
        },
        credentials_dir: dir.path().to_path_buf(),
        discovery_interfaces: Vec::new(),
        guard_cert: Sha256::digest(guard.der()).into(),
        instance_id: "current-instance".to_owned(),
        device_requests: Arc::new(tokio::sync::Semaphore::new(1)),
        cancel: base::tokio_util::sync::CancellationToken::new(),
    };
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let incoming = base_rpc::tcp_incoming_from_std(listener).unwrap();
    let mut server = base_rpc::build_server(&RpcServerConfig {
        tls: Some(RpcServerTlsConfig {
            certificate_pem: server.pem().into_bytes(),
            private_key_pem: server_key.serialize_pem().into_bytes(),
            client_ca_pem: Some(ca_pem.clone()),
            client_auth_optional: false,
            handshake_timeout: Duration::from_secs(3),
        }),
        ..RpcServerConfig::default()
    })
    .unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        server
            .add_service(OnvifCatalogServer::new(rpc))
            .serve_with_incoming_shutdown(incoming, async move {
                stopped.await.unwrap();
            })
            .await
            .unwrap();
    });
    for (certificate, key, instance, expected) in [
        (&guard, &guard_key, "current-instance", tonic::Code::Ok),
        (
            &guard,
            &guard_key,
            "old-instance",
            tonic::Code::PermissionDenied,
        ),
        (
            &other_node,
            &other_key,
            "current-instance",
            tonic::Code::PermissionDenied,
        ),
    ] {
        let mut config = RpcChannelConfig::new(format!("https://{address}"));
        config.tls = Some(RpcClientTlsConfig {
            domain_name: Some("localhost".to_owned()),
            ca_certificate_pem: Some(ca_pem.clone()),
            client_certificate_pem: Some(certificate.pem().into_bytes()),
            client_private_key_pem: Some(key.serialize_pem().into_bytes()),
            use_native_roots: false,
            handshake_timeout: Duration::from_secs(3),
        });
        let mut client = OnvifCatalogClient::new(base_rpc::connect_channel(&config).await.unwrap());
        let mut request = Request::new(ListDevicesRequest {});
        request
            .metadata_mut()
            .insert("x-gmv-onvif-instance", instance.parse().unwrap());
        let result = client.list_devices(request).await;
        if expected == tonic::Code::Ok {
            assert_eq!(result.unwrap().into_inner().devices, []);
        } else {
            assert_eq!(result.unwrap_err().code(), expected);
        }
    }
    stop.send(()).unwrap();
    task.await.unwrap();
    catalog.close().await;
}
