use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use base::tokio;
use gmv_protocol::session::onvif::v1::{
    Device, DeviceRequest, DiscoverRequest, DiscoverResponse, DiscoveryCandidate, EnrollRequest,
    ListCredentialRefsRequest, ListCredentialRefsResponse, ListDevicesRequest, ListDevicesResponse,
    RefreshRequest, onvif_catalog_server::OnvifCatalog,
};
use sha2::{Digest as _, Sha256};
use tonic::{Request, Response, Status};

use crate::catalog::Catalog;
use crate::{credentials, device};

#[cfg(test)]
mod tests;

#[derive(Clone)]
pub(crate) struct CatalogRpc {
    pub catalog: Catalog,
    pub policy: device::Policy,
    pub credentials_dir: PathBuf,
    pub discovery_interfaces: Vec<Ipv4Addr>,
    pub guard_cert: [u8; 32],
    pub instance_id: String,
    pub device_requests: Arc<tokio::sync::Semaphore>,
    pub cancel: base::tokio_util::sync::CancellationToken,
}

impl CatalogRpc {
    pub(crate) fn authorized<T>(&self, request: &Request<T>) -> Result<(), Status> {
        if self.cancel.is_cancelled() {
            return Err(Status::cancelled("ONVIF service is shutting down"));
        }
        let authorized = request
            .peer_certs()
            .and_then(|chain| {
                chain
                    .first()
                    .map(|certificate| Sha256::digest(certificate.as_ref())[..] == self.guard_cert)
            })
            .unwrap_or(false);
        if authorized
            && request
                .metadata()
                .get("x-gmv-onvif-instance")
                .is_some_and(|value| value.as_bytes() == self.instance_id.as_bytes())
        {
            Ok(())
        } else {
            Err(Status::permission_denied(
                "ONVIF catalog requires the configured Guard identity",
            ))
        }
    }

    async fn inspect(
        &self,
        endpoint: &url::Url,
        reference: &str,
    ) -> Result<device::Inventory, Status> {
        let _permit = self
            .device_requests
            .try_acquire()
            .map_err(|_| Status::resource_exhausted("ONVIF device request limit reached"))?;
        let credential = credentials::open(&self.credentials_dir, reference).await?;
        let ip = match endpoint.host() {
            Some(url::Host::Ipv4(ip)) => std::net::IpAddr::V4(ip),
            Some(url::Host::Ipv6(ip)) => std::net::IpAddr::V6(ip),
            _ => {
                return Err(Status::permission_denied(
                    "ONVIF address has no approved device IP",
                ));
            }
        };
        if !credential.device_ips.contains(&ip) {
            return Err(Status::permission_denied(
                "ONVIF credential is not registered for this device address",
            ));
        }
        tokio::select! {
            biased;
            () = self.cancel.cancelled() => Err(Status::cancelled("ONVIF service is shutting down")),
            result = tokio::time::timeout(Duration::from_secs(25), device::inspect(&self.policy, endpoint, &credential)) => {
                result.map_err(|_| Status::deadline_exceeded("ONVIF catalog query timed out"))?
            }
        }
    }
}

#[tonic::async_trait]
impl OnvifCatalog for CatalogRpc {
    async fn discover(
        &self,
        request: Request<DiscoverRequest>,
    ) -> Result<Response<DiscoverResponse>, Status> {
        self.authorized(&request)?;
        let interface_addresses = self
            .discovery_interfaces
            .iter()
            .map(ToString::to_string)
            .collect();
        if request.get_ref().interface_address.is_empty() {
            return Ok(Response::new(DiscoverResponse {
                candidates: Vec::new(),
                interface_addresses,
            }));
        }
        let interface = request
            .into_inner()
            .interface_address
            .parse::<Ipv4Addr>()
            .map_err(|_| Status::invalid_argument("invalid IPv4 discovery interface"))?;
        if !self.discovery_interfaces.contains(&interface) {
            return Err(Status::permission_denied(
                "ONVIF discovery interface is not enabled",
            ));
        }
        let _permit = self
            .device_requests
            .try_acquire()
            .map_err(|_| Status::resource_exhausted("ONVIF device request limit reached"))?;
        let discovery_interfaces = [interface];
        let discovered = tokio::select! {
            biased;
            () = self.cancel.cancelled() => return Err(Status::cancelled("ONVIF service is shutting down")),
            result = oxvif::discovery::probe_result_on(Duration::from_secs(3), &discovery_interfaces) => {
                result.map_err(|_| Status::unavailable("ONVIF discovery socket failed"))?
            }
        };
        let candidates = discovered
            .into_iter()
            .filter_map(|candidate| {
                let mut device_service_addresses: Vec<_> = candidate
                    .xaddrs
                    .iter()
                    .filter_map(|address| {
                        self.policy
                            .device_address(address)
                            .ok()
                            .map(|url| url.to_string())
                    })
                    .collect();
                device_service_addresses.sort_unstable();
                device_service_addresses.dedup();
                let endpoint_reference = candidate.endpoint;
                // WS-Discovery endpoint references are untrusted. Expose UUID references only.
                let is_uuid = endpoint_reference
                    .strip_prefix("urn:uuid:")
                    .is_some_and(|reference| uuid::Uuid::parse_str(reference).is_ok());
                if device_service_addresses.is_empty() || !is_uuid {
                    return None;
                }
                Some(DiscoveryCandidate {
                    endpoint_reference,
                    device_service_addresses,
                })
            })
            .take(256)
            .collect();
        Ok(Response::new(DiscoverResponse {
            candidates,
            interface_addresses,
        }))
    }

    async fn list_credential_refs(
        &self,
        request: Request<ListCredentialRefsRequest>,
    ) -> Result<Response<ListCredentialRefsResponse>, Status> {
        self.authorized(&request)?;
        let credential_refs = credentials::list(&self.credentials_dir).await?;
        Ok(Response::new(ListCredentialRefsResponse {
            credential_refs,
        }))
    }

    async fn enroll(&self, request: Request<EnrollRequest>) -> Result<Response<Device>, Status> {
        self.authorized(&request)?;
        let request = request.into_inner();
        let endpoint = self
            .policy
            .device_address(&request.device_service_address)?;
        let previous = self.catalog.enrollment(endpoint.as_str()).await?;
        if previous
            .as_ref()
            .is_some_and(|row| row.credential_ref != request.credential_ref)
        {
            return Err(Status::already_exists(
                "ONVIF address is registered with another credential",
            ));
        }
        let inventory = self.inspect(&endpoint, &request.credential_ref).await?;
        let snapshot = if let Some(previous) = previous {
            self.catalog
                .refresh(&previous, endpoint.as_str(), inventory)
                .await?
        } else {
            self.catalog
                .enroll(endpoint.as_str(), &request.credential_ref, inventory)
                .await?
        };
        Ok(Response::new(snapshot))
    }

    async fn list_devices(
        &self,
        request: Request<ListDevicesRequest>,
    ) -> Result<Response<ListDevicesResponse>, Status> {
        self.authorized(&request)?;
        Ok(Response::new(ListDevicesResponse {
            devices: self.catalog.list().await?,
        }))
    }

    async fn get_device(
        &self,
        request: Request<DeviceRequest>,
    ) -> Result<Response<Device>, Status> {
        self.authorized(&request)?;
        let record = self.catalog.get(&request.get_ref().device_id).await?;
        Ok(Response::new(record.snapshot))
    }

    async fn refresh(&self, request: Request<RefreshRequest>) -> Result<Response<Device>, Status> {
        self.authorized(&request)?;
        let request = request.into_inner();
        let record = self.catalog.get(&request.device_id).await?;
        if record.snapshot.revision != request.expected_revision {
            return Err(Status::aborted("ONVIF catalog revision changed"));
        }
        if request.confirm_rebind.is_some() && !request.confirm_rebinds.is_empty() {
            return Err(Status::invalid_argument(
                "use only one ONVIF confirmation field",
            ));
        }
        let confirmations = request
            .confirm_rebind
            .as_ref()
            .map_or(request.confirm_rebinds.as_slice(), std::slice::from_ref);
        let address = if request.device_service_address.is_empty() {
            &record.address
        } else {
            &request.device_service_address
        };
        let endpoint = self.policy.device_address(address)?;
        let refreshed = match self.inspect(&endpoint, &record.credential_ref).await {
            Ok(inventory) => {
                self.catalog
                    .refresh_confirmed(&record, endpoint.as_str(), inventory, confirmations)
                    .await
            }
            Err(error) => Err(error),
        };
        match refreshed {
            Ok(snapshot) => Ok(Response::new(snapshot)),
            Err(error) => {
                if address == &record.address
                    && !matches!(
                        error.code(),
                        tonic::Code::Aborted
                            | tonic::Code::ResourceExhausted
                            | tonic::Code::Cancelled
                    )
                {
                    self.catalog.mark_stale(&record).await?;
                }
                Err(error)
            }
        }
    }
}
