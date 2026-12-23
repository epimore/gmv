mod authority;
use crate::{catalog::now_ms, credentials, device, rpc::CatalogRpc};
use base::{
    futures::{StreamExt as _, stream},
    serde::Deserialize,
    tokio::{self, sync::Mutex},
    utils::rt::GlobalRuntime,
};
use base_db::sqlx::{self, Row, SqlitePool};
use base_rpc::{RpcChannelConfig, RpcClientTlsConfig, TlsFileConfig};
use gmv_protocol::common::v1::{NodeKind, OperationRef};
use gmv_protocol::guard::v1::{
    AllocateStreamRequest, LeaseRequest, QueryRouteRequest, RevokeOnvifSubscriptionTicketsRequest,
    RouteState, guard_control_client::GuardControlClient,
};
use gmv_protocol::session::onvif::v1::{
    DeviceTeardown, LiveState, LiveSubscription, PullBinding, PullSubscriptionRelease,
    SourceSelection, StartLiveRequest, SubscriptionRequest, onvif_live_server::OnvifLive,
    onvif_pull_client::OnvifPullClient,
};
use prost::Message as _;
use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    sync::{Arc, Weak},
    time::Duration,
};
use tonic::{Request, Response, Status, transport::Channel};
use url::Url;
use uuid::Uuid;

const HOLD_MS: i64 = 45_000;
const AUTHORITY_MS: i64 = 8 * 60 * 60 * 1000;

#[derive(Deserialize)]
#[serde(crate = "base::serde", deny_unknown_fields)]
pub(crate) struct LiveConfig {
    ca: PathBuf,
    certificate: PathBuf,
    private_key: PathBuf,
    #[serde(default)]
    allow_legacy_md5: bool,
    streams: BTreeMap<String, StreamPeer>,
}
#[derive(Deserialize)]
#[serde(crate = "base::serde", deny_unknown_fields)]
struct StreamPeer {
    endpoint: String,
    certificate_sha256: String,
}
struct Peer {
    endpoint: Url,
    fingerprint: [u8; 32],
}

#[derive(Clone)]
pub(crate) struct Live(Arc<Inner>);
type InputMutations = HashMap<(String, String), Weak<Mutex<()>>>;

struct Inner {
    catalog: CatalogRpc,
    node_id: String,
    zone: String,
    guard: RpcChannelConfig,
    tls: RpcClientTlsConfig,
    peers: BTreeMap<String, Peer>,
    allow_legacy_md5: bool,
    mutations: Mutex<InputMutations>,
    contexts: Mutex<HashMap<String, authority::Grant>>,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum PullRoute {
    Active,
    Pending,
    Revoked,
    Stale,
}

struct Input {
    source: SourceSelection,
    id: String,
    binding: Option<PullBinding>,
    codec: String,
    state: i32,
    shared_expires: i64,
    teardown_confirmed: bool,
}

impl Live {
    pub async fn create(
        config: LiveConfig,
        catalog: CatalogRpc,
        node_id: String,
        zone: String,
        guard: RpcChannelConfig,
        runtime: &GlobalRuntime,
    ) -> Result<Self, Status> {
        let peers = config
            .streams
            .into_iter()
            .map(|(node, peer)| {
                let endpoint = Url::parse(&peer.endpoint)
                    .map_err(|_| Status::invalid_argument("invalid pull peer endpoint"))?;
                let fingerprint = crate::app::decode_fingerprint(&peer.certificate_sha256)
                    .ok_or_else(|| {
                        Status::invalid_argument("invalid Stream certificate fingerprint")
                    })?;
                if endpoint.scheme() != "https"
                    || endpoint.host().is_none()
                    || !endpoint.username().is_empty()
                    || endpoint.password().is_some()
                    || endpoint.query().is_some()
                    || endpoint.fragment().is_some()
                    || endpoint.path() != "/"
                {
                    return Err(Status::invalid_argument(
                        "pull peer requires an HTTPS origin",
                    ));
                }
                Ok((
                    node,
                    Peer {
                        endpoint,
                        fingerprint,
                    },
                ))
            })
            .collect::<Result<BTreeMap<_, _>, Status>>()?;
        if peers.is_empty() {
            return Err(Status::invalid_argument(
                "ONVIF live requires trusted Stream peers",
            ));
        }
        let tls = base_rpc::load_client_tls_from_files(&TlsFileConfig {
            ca_certificate_path: Some(config.ca),
            client_certificate_path: Some(config.certificate),
            client_private_key_path: Some(config.private_key),
            ..TlsFileConfig::default()
        })
        .map_err(|_| Status::invalid_argument("invalid ONVIF live TLS configuration"))?;
        sqlx::raw_sql("
            CREATE TABLE IF NOT EXISTS onvif_input (
                id TEXT PRIMARY KEY, device_id TEXT NOT NULL, profile_id TEXT NOT NULL,
                source BLOB NOT NULL, binding BLOB, codec TEXT NOT NULL,
                teardown_confirmed INTEGER NOT NULL DEFAULT 0,
                state INTEGER NOT NULL CHECK(state IN (1, 2, 3, 5))
            );
            CREATE UNIQUE INDEX IF NOT EXISTS onvif_input_source ON onvif_input(device_id, profile_id) WHERE state IN (1, 2, 5);
            CREATE TABLE IF NOT EXISTS onvif_hold (
                id TEXT PRIMARY KEY, consumer TEXT NOT NULL, input_id TEXT NOT NULL REFERENCES onvif_input(id),
                expires INTEGER NOT NULL, stopped INTEGER NOT NULL DEFAULT 0
            );
            CREATE INDEX IF NOT EXISTS onvif_hold_input ON onvif_hold(input_id, stopped, expires);
            CREATE TABLE IF NOT EXISTS onvif_hold_released (
                subscription_id TEXT PRIMARY KEY REFERENCES onvif_hold(id)
            );
            UPDATE onvif_input SET state = 5 WHERE state IN (1, 2);
        ").execute(catalog.catalog.pool()).await.map_err(db_error)?;
        let live = Self(Arc::new(Inner {
            catalog,
            node_id,
            zone,
            guard,
            tls,
            peers,
            allow_legacy_md5: config.allow_legacy_md5,
            mutations: Mutex::new(HashMap::new()),
            contexts: Mutex::new(HashMap::new()),
        }));
        let manager = live.clone();
        let cancel = runtime.cancel.clone();
        runtime.spawn("onvif-live-reconcile", async move {
            let mut interval = tokio::time::interval(Duration::from_secs(2));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    () = cancel.cancelled() => break,
                    _ = interval.tick() => {
                        tokio::select! {
                            () = cancel.cancelled() => break,
                            result = manager.sweep() => if let Err(error) = result {
                                base::log::warn!("ONVIF live reconciliation deferred: {:?}", error.code());
                            }
                        }
                    }
                }
            }
        }).map_err(|_| Status::internal("cannot start ONVIF reconciliation"))?;
        Ok(live)
    }

    fn pool(&self) -> &SqlitePool {
        self.0.catalog.catalog.pool()
    }

    async fn mutation(&self, device_id: &str, profile_id: &str) -> Arc<Mutex<()>> {
        let mut locks = self.0.mutations.lock().await;
        let key = (device_id.to_owned(), profile_id.to_owned());
        if let Some(lock) = locks.get(&key).and_then(Weak::upgrade) {
            return lock;
        }
        locks.retain(|_, lock| lock.strong_count() != 0);
        let lock = Arc::new(Mutex::new(()));
        locks.insert(key, Arc::downgrade(&lock));
        lock
    }

    async fn guard(&self) -> Result<GuardControlClient<Channel>, Status> {
        Ok(GuardControlClient::new(
            base_rpc::connect_channel(&self.0.guard)
                .await
                .map_err(|_| Status::unavailable("Guard control unavailable"))?,
        ))
    }
    async fn pull_route(&self, binding: &PullBinding) -> Result<PullRoute, Status> {
        match self
            .guard()
            .await?
            .query_route(QueryRouteRequest {
                route_id: binding.route_id.clone(),
            })
            .await
        {
            Ok(route) => {
                let route = route.into_inner();
                let matches_binding = route.route_id == binding.route_id
                    && route.owner.is_some_and(|owner| {
                        owner.node_id == binding.stream_node_id
                            && owner.instance_id == binding.stream_instance_id
                            && owner.kind == NodeKind::Stream as i32
                    })
                    && route
                        .resource
                        .is_some_and(|resource| resource.resource_id == binding.stream_id);
                Ok(match (matches_binding, RouteState::try_from(route.state)) {
                    (true, Ok(RouteState::Allocated | RouteState::Running)) => PullRoute::Active,
                    (true, Ok(RouteState::Reconciling)) => PullRoute::Pending,
                    (true, Ok(RouteState::Closed)) => PullRoute::Revoked,
                    _ => PullRoute::Stale,
                })
            }
            Err(error) if error.code() == tonic::Code::NotFound => Ok(PullRoute::Pending),
            Err(error) => Err(error),
        }
    }

    async fn stream(&self, binding: &PullBinding) -> Result<OnvifPullClient<Channel>, Status> {
        let peer = self
            .0
            .peers
            .get(&binding.stream_node_id)
            .ok_or_else(|| Status::permission_denied("untrusted Stream peer"))?;
        let mut config = RpcChannelConfig::new(peer.endpoint.as_str());
        config.connect_timeout = Duration::from_secs(2);
        config.request_timeout = Duration::from_secs(4);
        config.tls = Some(self.0.tls.clone());
        Ok(OnvifPullClient::new(
            base_rpc::connect_channel(&config)
                .await
                .map_err(|_| Status::unavailable("Stream pull RPC unavailable"))?,
        ))
    }
    async fn input(&self, id: &str) -> Result<Input, Status> {
        let row = sqlx::query(
            "SELECT i.*, COALESCE((SELECT MAX(expires) FROM onvif_hold h WHERE h.input_id = i.id AND h.stopped = 0), 0) expires
             FROM onvif_input i WHERE id = ?",
        ).bind(id).fetch_optional(self.pool()).await.map_err(db_error)?.ok_or_else(|| Status::not_found("ONVIF input not found"))?;
        let source: Vec<u8> = row.try_get("source").map_err(db_error)?;
        let binding: Option<Vec<u8>> = row.try_get("binding").map_err(db_error)?;
        let invalid = |_| Status::internal("invalid durable ONVIF state");
        Ok(Input {
            source: SourceSelection::decode(source.as_slice()).map_err(invalid)?,
            id: row.try_get("id").map_err(db_error)?,
            binding: binding
                .as_deref()
                .map(PullBinding::decode)
                .transpose()
                .map_err(invalid)?,
            codec: row.try_get("codec").map_err(db_error)?,
            state: row.try_get("state").map_err(db_error)?,
            shared_expires: row.try_get("expires").map_err(db_error)?,
            teardown_confirmed: row.try_get("teardown_confirmed").map_err(db_error)?,
        })
    }

    async fn profile(&self, source: &SourceSelection) -> Result<String, Status> {
        let record = self.0.catalog.catalog.get(&source.device_id).await?;
        if record.snapshot.stale || record.snapshot.revision != source.catalog_revision {
            return Err(Status::failed_precondition(
                "ONVIF source revision changed or is stale",
            ));
        }
        record
            .snapshot
            .channels
            .into_iter()
            .find(|channel| channel.channel_id == source.channel_id)
            .and_then(|channel| {
                channel
                    .profiles
                    .into_iter()
                    .find(|profile| profile.profile_id == source.profile_id)
            })
            .map(|profile| profile.encoding)
            .ok_or_else(|| Status::not_found("ONVIF channel profile does not exist"))
    }

    async fn reserve(&self, input: &Input) -> Result<PullBinding, Status> {
        let record = self.0.catalog.catalog.get(&input.source.device_id).await?;
        let credential =
            credentials::open(&self.0.catalog.credentials_dir, &record.credential_ref).await?;
        let uri = tokio::time::timeout(
            Duration::from_secs(18),
            device::stream_uri(&self.0.catalog.policy, &record, &credential, &input.source),
        )
        .await
        .map_err(|_| Status::deadline_exceeded("ONVIF GetStreamUri timed out"))??;
        self.profile(&input.source).await?;
        let allocation = self
            .guard()
            .await?
            .allocate_stream(AllocateStreamRequest {
                operation: Some(OperationRef {
                    operation_id: input.id.clone(),
                    idempotency_key: input.id.clone(),
                }),
                stream_id: input.id.clone(),
                stream_type: "onvif.pull.tcp".to_owned(),
                constraints: [("zone".to_owned(), self.0.zone.clone())].into(),
            })
            .await?
            .into_inner();
        let stream = allocation
            .stream_node
            .ok_or_else(|| Status::unavailable("Guard did not allocate a Stream"))?;
        let peer = self
            .0
            .peers
            .get(&stream.node_id)
            .ok_or_else(|| Status::permission_denied("allocated Stream peer is untrusted"))?;
        if stream.kind != NodeKind::Stream as i32
            || stream.instance_id.is_empty()
            || !allocation.endpoints.iter().any(|endpoint| {
                endpoint.name == "onvif-pull"
                    && endpoint.scheme == "grpcs"
                    && Some(endpoint.host.as_str()) == peer.endpoint.host_str()
                    && Some(endpoint.port) == peer.endpoint.port_or_known_default().map(u32::from)
            })
        {
            return Err(Status::permission_denied(
                "allocated Stream endpoint does not match deployment configuration",
            ));
        }
        let binding = PullBinding {
            grant_id: Uuid::now_v7().to_string(),
            stream_id: input.id.clone(),
            stream_node_id: stream.node_id,
            stream_instance_id: stream.instance_id,
            session_node_id: self.0.node_id.clone(),
            session_instance_id: self.0.catalog.instance_id.clone(),
            route_id: allocation.route_id,
            lease_id: allocation.lease_id,
            generation: 1,
            deadline_epoch_ms: now_ms() + AUTHORITY_MS,
            source: Some(input.source.clone()),
        };
        sqlx::query("UPDATE onvif_input SET binding = ? WHERE id = ? AND state = 1")
            .bind(binding.encode_to_vec())
            .bind(&input.id)
            .execute(self.pool())
            .await
            .map_err(db_error)?;
        self.0
            .contexts
            .lock()
            .await
            .insert(input.id.clone(), authority::Grant::new(uri));
        Ok(binding)
    }

    async fn close(&self, input: &mut Input) -> Result<(), Status> {
        sqlx::query("UPDATE onvif_input SET state = 5 WHERE id = ? AND state IN (1, 2)")
            .bind(&input.id)
            .execute(self.pool())
            .await
            .map_err(db_error)?;
        input.state = 5;
        if let Some(grant) = self.0.contexts.lock().await.get_mut(&input.id) {
            grant.revoke();
        }
        let release = if let Some(binding) = &input.binding {
            let mut client = self.stream(binding).await?;
            let response = client.stop_pull(binding.clone()).await;
            let confirmed = match response {
                Ok(value) if value.get_ref().state == LiveState::Stopped as i32 => {
                    value.get_ref().device_teardown_confirmed
                }
                Err(error) if error.code() == tonic::Code::NotFound => false,
                _ => return Err(Status::unavailable("Stream has not confirmed pull closure")),
            };
            sqlx::query("UPDATE onvif_input SET teardown_confirmed = MAX(teardown_confirmed, ?) WHERE id = ? AND state = 5")
                .bind(confirmed)
                .bind(&input.id)
                .execute(self.pool())
                .await
                .map_err(db_error)?;
            input.teardown_confirmed |= confirmed;
            Some(lease(binding))
        } else {
            // Guard derives these identities from the durable allocation operation ID.
            let route_id = format!("route-{}", input.id);
            match self
                .guard()
                .await?
                .query_route(QueryRouteRequest {
                    route_id: route_id.clone(),
                })
                .await
            {
                Ok(route) => {
                    let route = route.into_inner();
                    let owner = route
                        .owner
                        .filter(|owner| owner.kind == NodeKind::Stream as i32)
                        .ok_or_else(|| {
                            Status::failed_precondition("ONVIF allocation owner does not match")
                        })?;
                    if route.route_id != route_id
                        || route
                            .resource
                            .is_none_or(|resource| resource.resource_id != input.id)
                    {
                        return Err(Status::failed_precondition(
                            "ONVIF allocation identity does not match",
                        ));
                    }
                    Some(LeaseRequest {
                        route_id,
                        lease_id: format!("lease-{}", input.id),
                        expected_instance_id: owner.instance_id,
                        error: None,
                    })
                }
                Err(error) if error.code() == tonic::Code::NotFound => None,
                Err(error) => return Err(error),
            }
        };
        if let Some(release) = release {
            match self.guard().await?.release_lease(release).await {
                Ok(_) => {}
                Err(error) if error.code() == tonic::Code::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        self.0.contexts.lock().await.remove(&input.id);
        sqlx::query("UPDATE onvif_input SET state = 3 WHERE id = ? AND state = 5")
            .bind(&input.id)
            .execute(self.pool())
            .await
            .map_err(db_error)?;
        input.state = 3;
        Ok(())
    }

    async fn observation(&self, input: &mut Input, start: bool) -> Result<(), Status> {
        let binding = input
            .binding
            .as_ref()
            .ok_or_else(|| Status::internal("ONVIF allocation absent"))?;
        let mut client = self.stream(binding).await?;
        let observation = if start {
            client.start_pull(binding.clone()).await?
        } else {
            client.query_pull(binding.clone()).await?
        }
        .into_inner();
        match LiveState::try_from(observation.state) {
            Ok(LiveState::Ready) if input.codec.eq_ignore_ascii_case(&observation.codec) => {
                if input.state == 1 {
                    self.guard().await?.confirm_lease(lease(binding)).await?;
                    sqlx::query("UPDATE onvif_input SET state = 2 WHERE id = ? AND state = 1")
                        .bind(&input.id)
                        .execute(self.pool())
                        .await
                        .map_err(db_error)?;
                }
                input.state = 2;
            }
            Ok(LiveState::Starting) => input.state = 1,
            _ => {
                self.close(input).await?;
                return Err(Status::failed_precondition(
                    "Stream could not establish ONVIF video",
                ));
            }
        }
        Ok(())
    }
    async fn reclaim_hold(&self, input: &Input, subscription_id: &str) -> Result<(), Status> {
        let released: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM onvif_hold_released WHERE subscription_id = ?)",
        )
        .bind(subscription_id)
        .fetch_one(self.pool())
        .await
        .map_err(db_error)?;
        if released {
            return Ok(());
        }
        if let Some(binding) = &input.binding {
            self.stream(binding)
                .await?
                .release_pull_subscription(PullSubscriptionRelease {
                    binding: Some(binding.clone()),
                    subscription_id: subscription_id.to_owned(),
                })
                .await?;
            self.guard()
                .await?
                .revoke_onvif_subscription_tickets(RevokeOnvifSubscriptionTicketsRequest {
                    allocation: Some(lease(binding)),
                    stream_id: input.id.clone(),
                    subscription_id: subscription_id.to_owned(),
                })
                .await?;
        }
        sqlx::query(
            "INSERT INTO onvif_hold_released (subscription_id) VALUES (?) ON CONFLICT DO NOTHING",
        )
        .bind(subscription_id)
        .execute(self.pool())
        .await
        .map_err(db_error)?;
        Ok(())
    }

    async fn sweep_input(&self, id: &str) -> Result<(), Status> {
        let mut input = self.input(id).await?;
        let now = now_ms();
        let expired: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM onvif_hold h WHERE input_id = ? AND (stopped = 1 OR expires <= ?)
             AND NOT EXISTS (SELECT 1 FROM onvif_hold_released r WHERE r.subscription_id = h.id)",
        )
        .bind(id)
        .bind(now)
        .fetch_all(self.pool())
        .await
        .map_err(db_error)?;
        let upstream =
            if input.state == 5 || (matches!(input.state, 1 | 2) && input.shared_expires <= now) {
                self.close(&mut input).await
            } else {
                Ok(())
            };
        for subscription_id in expired {
            if let Err(error) = self.reclaim_hold(&input, &subscription_id).await {
                base::log::warn!(
                    "ONVIF subscription cleanup pending: input_id={id}, subscription_id={subscription_id}, code={:?}",
                    error.code()
                );
            }
        }
        upstream
    }

    async fn sweep(&self) -> Result<(), Status> {
        self.0
            .mutations
            .lock()
            .await
            .retain(|_, lock| lock.strong_count() != 0);
        let candidates: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT i.id, i.device_id, i.profile_id FROM onvif_input i WHERE i.state = 5 OR
             (i.state IN (1, 2) AND NOT EXISTS (SELECT 1 FROM onvif_hold h
               WHERE h.input_id = i.id AND h.stopped = 0 AND h.expires > ?)) OR
             EXISTS (SELECT 1 FROM onvif_hold h WHERE h.input_id = i.id AND (h.stopped = 1 OR h.expires <= ?)
               AND NOT EXISTS (SELECT 1 FROM onvif_hold_released r WHERE r.subscription_id = h.id))
             ORDER BY i.id DESC",
        )
        .bind(now_ms())
        .bind(now_ms())
        .fetch_all(self.pool())
        .await
        .map_err(db_error)?;
        let mut by_source = HashMap::<_, Vec<_>>::new();
        for (id, device_id, profile_id) in candidates {
            by_source
                .entry((device_id, profile_id))
                .or_default()
                .push(id);
        }
        stream::iter(by_source)
            .for_each_concurrent(16, |((device_id, profile_id), ids)| async move {
                let mutation = self.mutation(&device_id, &profile_id).await;
                let Ok(_guard) = mutation.try_lock() else {
                    return;
                };
                for id in ids {
                    if let Err(error) = self.sweep_input(&id).await {
                        base::log::warn!(
                            "ONVIF cleanup pending: input_id={id}, code={:?}",
                            error.code()
                        );
                    }
                }
            })
            .await;
        Ok(())
    }

    async fn create_input(
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        source: &SourceSelection,
        codec: &str,
    ) -> Result<String, Status> {
        let id = format!("onvif-{}", Uuid::now_v7());
        sqlx::query("INSERT INTO onvif_input (id, device_id, profile_id, source, codec, state) VALUES (?, ?, ?, ?, ?, 1)")
            .bind(&id).bind(&source.device_id).bind(&source.profile_id).bind(source.encode_to_vec())
            .bind(codec).execute(&mut **tx).await.map_err(db_error)?;
        Ok(id)
    }

    async fn active_source(&self, source: &SourceSelection) -> Result<Option<Input>, Status> {
        let id: Option<String> = sqlx::query_scalar(
            "SELECT id FROM onvif_input WHERE device_id = ? AND profile_id = ? AND state IN (1, 2, 5)",
        ).bind(&source.device_id).bind(&source.profile_id).fetch_optional(self.pool()).await.map_err(db_error)?;
        match id {
            Some(id) => self.input(&id).await.map(Some),
            None => Ok(None),
        }
    }

    async fn resume(&self, mut old: Input) -> Result<Input, Status> {
        if old.state != 3 {
            self.close(&mut old).await?;
        }
        let prior = self.active_source(&old.source).await?;
        if prior
            .as_ref()
            .is_some_and(|input| input.source != old.source || input.state == 5)
        {
            return Err(Status::failed_precondition(
                "ONVIF catalog or grant changed during recovery",
            ));
        }
        let mut tx = self
            .pool()
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(db_error)?;
        let id = if let Some(input) = prior {
            input.id
        } else {
            Self::create_input(&mut tx, &old.source, &old.codec).await?
        };
        sqlx::query(
            "UPDATE onvif_hold SET input_id = ? WHERE input_id = ? AND stopped = 0 AND expires > ?",
        )
        .bind(&id)
        .bind(old.id)
        .bind(now_ms())
        .execute(&mut *tx)
        .await
        .map_err(db_error)?;
        tx.commit().await.map_err(db_error)?;
        let mut input = self.input(&id).await?;
        if input.state == 1 {
            if input.binding.is_none() {
                input.binding = Some(self.reserve(&input).await?);
            }
            self.observation(&mut input, true).await?;
        }
        Ok(input)
    }

    async fn hold(&self, req: &SubscriptionRequest) -> Result<(Input, bool, i64), Status> {
        let (id, stopped, expires): (String, bool, i64) = sqlx::query_as(
            "SELECT input_id, stopped, expires FROM onvif_hold WHERE id = ? AND consumer = ?",
        )
        .bind(&req.subscription_id)
        .bind(&req.consumer_id)
        .fetch_optional(self.pool())
        .await
        .map_err(db_error)?
        .ok_or_else(|| Status::not_found("ONVIF subscription not found"))?;
        Ok((self.input(&id).await?, stopped, expires))
    }

    async fn lock_hold(
        &self,
        req: &SubscriptionRequest,
    ) -> Result<tokio::sync::OwnedMutexGuard<()>, Status> {
        let (input, _, _) = self.hold(req).await?;
        Ok(self
            .mutation(&input.source.device_id, &input.source.profile_id)
            .await
            .lock_owned()
            .await)
    }
}
#[tonic::async_trait]
impl OnvifLive for Live {
    async fn start_live(
        &self,
        request: Request<StartLiveRequest>,
    ) -> Result<Response<LiveSubscription>, Status> {
        self.0.catalog.authorized(&request)?;
        let req = request.into_inner();
        let source = req
            .source
            .ok_or_else(|| Status::invalid_argument("ONVIF source required"))?;
        if Uuid::parse_str(&req.subscription_id).is_err()
            || req.consumer_id.is_empty()
            || req.consumer_id.len() > 256
        {
            return Err(Status::invalid_argument(
                "invalid ONVIF subscription identity",
            ));
        }
        let _guard = self
            .mutation(&source.device_id, &source.profile_id)
            .await
            .lock_owned()
            .await;
        let codec = self.profile(&source).await?;
        if !matches!(codec.to_ascii_lowercase().as_str(), "h264" | "h265") {
            return Err(Status::unimplemented(
                "ONVIF profile encoder is unsupported",
            ));
        }
        let existing: Option<(String, String, bool, i64)> = sqlx::query_as(
            "SELECT input_id, consumer, stopped, expires FROM onvif_hold WHERE id = ?",
        )
        .bind(&req.subscription_id)
        .fetch_optional(self.pool())
        .await
        .map_err(db_error)?;
        let (id, expires) = if let Some((id, owner, stopped, expires)) = existing {
            if owner != req.consumer_id || self.input(&id).await?.source != source {
                return Err(Status::already_exists(
                    "ONVIF subscription content conflicts",
                ));
            }
            if stopped || expires <= now_ms() {
                return Err(Status::failed_precondition(
                    "ONVIF subscription has expired or closed",
                ));
            }
            (id, expires)
        } else {
            let mut prior = self.active_source(&source).await?;
            if let Some(input) = prior.as_mut()
                && (input.source != source || input.state == 5 || input.shared_expires <= now_ms())
            {
                self.close(input).await?;
                prior = None;
            }
            if let Some(binding) = prior.as_ref().and_then(|input| input.binding.as_ref())
                && self.pull_route(binding).await? != PullRoute::Active
            {
                return Err(Status::unavailable(
                    "pull route has not confirmed a new hold",
                ));
            }
            let mut tx = self
                .pool()
                .begin_with("BEGIN IMMEDIATE")
                .await
                .map_err(db_error)?;
            let id = match prior {
                Some(input) => input.id,
                None => Self::create_input(&mut tx, &source, &codec).await?,
            };
            let expires = now_ms() + HOLD_MS;
            let inserted = sqlx::query(
                "INSERT INTO onvif_hold (id, consumer, input_id, expires) VALUES (?, ?, ?, ?)
                 ON CONFLICT(id) DO NOTHING",
            )
            .bind(&req.subscription_id)
            .bind(&req.consumer_id)
            .bind(&id)
            .bind(expires)
            .execute(&mut *tx)
            .await
            .map_err(db_error)?;
            if inserted.rows_affected() == 0 {
                return Err(Status::already_exists(
                    "ONVIF subscription content conflicts",
                ));
            }
            tx.commit().await.map_err(db_error)?;
            (id, expires)
        };
        let mut input = self.input(&id).await?;
        if input.state == 1 && input.binding.is_none() {
            input.binding = Some(self.reserve(&input).await?);
        }
        if input.state == 1 {
            self.observation(&mut input, true).await?;
        }
        Ok(Response::new(subscription(
            &input,
            req.subscription_id,
            expires,
        )))
    }

    async fn renew_live(
        &self,
        request: Request<SubscriptionRequest>,
    ) -> Result<Response<LiveSubscription>, Status> {
        self.0.catalog.authorized(&request)?;
        let req = request.into_inner();
        let _guard = self.lock_hold(&req).await?;
        let (mut input, stopped, expires) = self.hold(&req).await?;
        if stopped || expires <= now_ms() {
            return Err(Status::failed_precondition(
                "ONVIF subscription is no longer active",
            ));
        }
        self.profile(&input.source).await?;
        let route = match &input.binding {
            Some(binding) if matches!(input.state, 1 | 2) => {
                match self.pull_route(binding).await? {
                    PullRoute::Pending => {
                        return Err(Status::unavailable(
                            "pull route is awaiting Guard reconciliation",
                        ));
                    }
                    PullRoute::Revoked => {
                        return Err(Status::permission_denied("pull route was revoked"));
                    }
                    route => Some(route),
                }
            }
            _ => None,
        };
        if matches!(input.state, 3 | 5) {
            input = self.resume(input).await?;
        } else if input.binding.is_none() {
            input.binding = Some(self.reserve(&input).await?);
            self.observation(&mut input, true).await?;
        } else if route == Some(PullRoute::Stale) {
            input = self.resume(input).await?;
        } else if let Err(error) = self.observation(&mut input, false).await {
            if matches!(
                error.code(),
                tonic::Code::NotFound | tonic::Code::PermissionDenied
            ) {
                input = self.resume(input).await?;
            } else {
                return Err(error);
            }
        }
        let now = now_ms();
        let expires: i64 = sqlx::query_scalar(
            "UPDATE onvif_hold SET expires = MAX(expires, ?)
             WHERE id = ? AND stopped = 0 AND expires > ? RETURNING expires",
        )
        .bind(now + HOLD_MS)
        .bind(&req.subscription_id)
        .bind(now)
        .fetch_optional(self.pool())
        .await
        .map_err(db_error)?
        .ok_or_else(|| Status::failed_precondition("ONVIF subscription is no longer active"))?;
        Ok(Response::new(subscription(
            &input,
            req.subscription_id,
            expires,
        )))
    }

    async fn query_live(
        &self,
        request: Request<SubscriptionRequest>,
    ) -> Result<Response<LiveSubscription>, Status> {
        self.0.catalog.authorized(&request)?;
        let req = request.into_inner();
        let _guard = self.lock_hold(&req).await?;
        let (input, stopped, expires) = self.hold(&req).await?;
        if stopped || expires <= now_ms() {
            return Err(Status::failed_precondition(
                "ONVIF subscription has stopped or expired",
            ));
        }
        self.profile(&input.source).await?;
        Ok(Response::new(subscription(
            &input,
            req.subscription_id,
            expires,
        )))
    }

    async fn stop_live(
        &self,
        request: Request<SubscriptionRequest>,
    ) -> Result<Response<LiveSubscription>, Status> {
        self.0.catalog.authorized(&request)?;
        let req = request.into_inner();
        let _guard = self.lock_hold(&req).await?;
        let (mut input, _, expires) = self.hold(&req).await?;
        sqlx::query("UPDATE onvif_hold SET stopped = 1 WHERE id = ?")
            .bind(&req.subscription_id)
            .execute(self.pool())
            .await
            .map_err(db_error)?;
        if matches!(input.state, 1 | 2 | 5)
            && self.input(&input.id).await?.shared_expires <= now_ms()
        {
            self.close(&mut input).await?;
        }
        self.reclaim_hold(&input, &req.subscription_id).await?;
        let mut reply = subscription(&input, req.subscription_id, expires);
        reply.state = LiveState::Stopped as i32;
        Ok(Response::new(reply))
    }
}

fn lease(binding: &PullBinding) -> LeaseRequest {
    LeaseRequest {
        lease_id: binding.lease_id.clone(),
        route_id: binding.route_id.clone(),
        expected_instance_id: binding.stream_instance_id.clone(),
        error: None,
    }
}
fn subscription(input: &Input, id: String, expires: i64) -> LiveSubscription {
    let mut value = LiveSubscription {
        stream_id: input.id.clone(),
        subscription_id: id,
        state: if input.state == 5 {
            LiveState::Failed as i32
        } else {
            input.state
        },
        codec: input.codec.clone(),
        expires_at_epoch_ms: expires,
        device_teardown: match (
            input.state,
            input.binding.is_some(),
            input.teardown_confirmed,
        ) {
            (3, true, true) => DeviceTeardown::Confirmed,
            (3, true, false) => DeviceTeardown::Unconfirmed,
            _ => DeviceTeardown::Unspecified,
        } as i32,
        ..LiveSubscription::default()
    };
    if let Some(binding) = &input.binding {
        value.stream_node_id.clone_from(&binding.stream_node_id);
        value
            .stream_instance_id
            .clone_from(&binding.stream_instance_id);
        value.lease_id.clone_from(&binding.lease_id);
        value.route_id.clone_from(&binding.route_id);
    }
    value
}
fn db_error(_: sqlx::Error) -> Status {
    base::log::error!("ONVIF live SQLite operation failed");
    Status::internal("ONVIF live state unavailable")
}
