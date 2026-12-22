use std::panic::AssertUnwindSafe;
use std::time::{Duration, Instant};

use base::futures::FutureExt;
use base::logger::episode::{EpisodeDecision, FailureEpisode};
use base::tokio::sync::oneshot;
use base::tokio::task::JoinHandle;
use base::tokio_util::sync::CancellationToken;

use crate::auth::Secret;
use crate::core::{GuardError, GuardResult};
use crate::integration::model::{
    Integration, IntegrationTransport, MqttRuntimeApplyState, MqttRuntimeConfig,
    MqttRuntimeRevision,
};
use crate::integration::secret::IntegrationSecretManager;
use crate::mqttc::{
    CommandIdRepository, MqttClientConfig, MqttCommandExecutor, MqttCommandPolicy,
    MqttProtocolVersion, MqttPublisher, MqttRuntime,
};
use crate::store::persistent::IntegrationRepository;

struct ActiveRuntime {
    revision: i64,
    cancel: CancellationToken,
    task: JoinHandle<GuardResult<()>>,
}

struct ReadyRuntime {
    publisher: MqttPublisher,
    activate_commands: Option<oneshot::Sender<()>>,
}

pub struct MqttRuntimeManager {
    integrations: IntegrationRepository,
    command_ids: CommandIdRepository,
    executor: MqttCommandExecutor,
    secrets: Option<IntegrationSecretManager>,
    publisher: MqttPublisher,
}

impl MqttRuntimeManager {
    pub fn new(
        integrations: IntegrationRepository,
        command_ids: CommandIdRepository,
        executor: MqttCommandExecutor,
        secrets: Option<IntegrationSecretManager>,
    ) -> Self {
        Self {
            integrations,
            command_ids,
            executor,
            secrets,
            publisher: MqttPublisher::disconnected(base_rpc::RetryPolicy::default()),
        }
    }

    pub fn publisher(&self) -> MqttPublisher {
        self.publisher.clone()
    }

    pub async fn run(self, cancel: CancellationToken) {
        let mut active = None;
        let mut retry = None;
        let mut failure_episode = FailureEpisode::default();
        let poll_interval = Duration::from_millis(500);
        let mut delay = poll_interval;
        loop {
            let result = base::tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                result = AssertUnwindSafe(async {
                    base::tokio::time::sleep(delay).await;
                    self.reconcile(&mut active, &mut retry).await
                }).catch_unwind() => result,
            };
            let reason = match result {
                Ok(Ok(())) => {
                    delay = poll_interval;
                    if let EpisodeDecision::Recovered { total, .. } =
                        failure_episode.record_success(Instant::now())
                    {
                        base::log::info!("MQTT manager resumed reconciliation: failures={total}");
                    }
                    continue;
                }
                Ok(Err(_)) => "reconcile_failed",
                Err(_) => "reconcile_panicked",
            };
            self.publisher.disconnect();
            stop_active(&mut active).await;
            delay = (delay * 2).min(Duration::from_secs(10));
            match failure_episode.record_failure(Instant::now()) {
                EpisodeDecision::Started => base::log::warn!(
                    "MQTT manager degraded: reason={reason}, retry_in_ms={}",
                    delay.as_millis()
                ),
                EpisodeDecision::Summary { total, .. } => base::log::warn!(
                    "MQTT manager remains degraded: reason={reason}, failures={total}"
                ),
                _ => {}
            }
        }
        self.publisher.disconnect();
        stop_active(&mut active).await;
    }

    async fn reconcile(
        &self,
        active: &mut Option<ActiveRuntime>,
        retry: &mut Option<(i64, Instant)>,
    ) -> GuardResult<()> {
        if let Some(runtime) = active.as_ref().filter(|runtime| runtime.task.is_finished()) {
            base::log::warn!(
                "MQTT runtime ended: action=mqtt_runtime, stage=run, outcome=degraded, revision={}",
                runtime.revision
            );
            self.publisher.disconnect();
            stop_active(active).await;
        }

        let integration = self.integrations.business_integration().await?;
        let config = self.integrations.mqtt_runtime_config().await?;
        let Some(integration) = integration.filter(|value| {
            value.enabled
                && value.transport == IntegrationTransport::Mqtt
                && (value.inbound_enabled || value.outbound_enabled)
        }) else {
            self.publisher.disconnect();
            stop_active(active).await;
            *retry = None;
            if let Some(config) = config
                && config.apply_state != MqttRuntimeApplyState::Disabled
            {
                self.integrations
                    .update_mqtt_runtime_state(
                        config.desired_revision,
                        config.active_revision,
                        MqttRuntimeApplyState::Disabled,
                        None,
                        None,
                        now_ms(),
                    )
                    .await?;
            }
            return Ok(());
        };
        let Some(config) = config else {
            self.publisher.disconnect();
            stop_active(active).await;
            *retry = None;
            return Ok(());
        };
        let revision = config.desired_revision;
        if active.as_ref().is_some_and(|runtime| {
            (config.apply_state == MqttRuntimeApplyState::Connected && runtime.revision == revision)
                || (config.apply_state == MqttRuntimeApplyState::Degraded
                    && config.active_revision == Some(runtime.revision))
        }) || (active.is_none()
            && config.apply_state == MqttRuntimeApplyState::Degraded
            && retry.is_some_and(|(failed, after)| failed == revision && Instant::now() < after))
        {
            return Ok(());
        }

        self.publisher.disconnect();
        stop_active(active).await;
        if !self
            .integrations
            .update_mqtt_runtime_state(
                revision,
                config.active_revision,
                MqttRuntimeApplyState::Applying,
                None,
                None,
                now_ms(),
            )
            .await?
        {
            return Ok(());
        }

        match self.connect_revision(&integration, revision, active).await {
            Ok(candidate) => {
                *retry = None;
                if self
                    .integrations
                    .update_mqtt_runtime_state(
                        revision,
                        Some(revision),
                        MqttRuntimeApplyState::Connected,
                        None,
                        None,
                        now_ms(),
                    )
                    .await?
                {
                    self.activate(candidate);
                    base::log::info!(
                        "MQTT runtime applied: action=mqtt_runtime, stage=apply, outcome=connected, revision={revision}"
                    );
                } else {
                    stop_active(active).await;
                }
            }
            Err((stage, reason)) => {
                if retry.is_none_or(|(failed, _)| failed != revision) {
                    base::log::warn!(
                        "action=mqtt_runtime, operation=apply, stage={stage}, outcome=failed, revision={revision}, reason={reason}"
                    );
                }
                *retry = Some((revision, Instant::now() + Duration::from_secs(30)));
                self.restore_active_revision(&integration, &config, active)
                    .await?;
            }
        }
        Ok(())
    }

    async fn restore_active_revision(
        &self,
        integration: &Integration,
        config: &MqttRuntimeConfig,
        active: &mut Option<ActiveRuntime>,
    ) -> GuardResult<()> {
        let Some(active_revision) = config
            .active_revision
            .filter(|revision| *revision != config.desired_revision)
        else {
            self.integrations
                .update_mqtt_runtime_state(
                    config.desired_revision,
                    None,
                    MqttRuntimeApplyState::Degraded,
                    Some("mqtt_connect_failed"),
                    Some("Unable to establish the MQTT connection"),
                    now_ms(),
                )
                .await?;
            return Ok(());
        };
        if !self
            .integrations
            .update_mqtt_runtime_state(
                config.desired_revision,
                Some(active_revision),
                MqttRuntimeApplyState::RollingBack,
                Some("mqtt_connect_failed"),
                Some("New MQTT configuration failed; restoring the active revision"),
                now_ms(),
            )
            .await?
        {
            return Ok(());
        }
        match self
            .connect_revision(integration, active_revision, active)
            .await
        {
            Ok(candidate) => {
                if self
                    .integrations
                    .update_mqtt_runtime_state(
                        config.desired_revision,
                        Some(active_revision),
                        MqttRuntimeApplyState::Degraded,
                        Some("mqtt_connect_failed"),
                        Some("New MQTT configuration failed; the previous revision is active"),
                        now_ms(),
                    )
                    .await?
                {
                    self.activate(candidate);
                } else {
                    stop_active(active).await;
                }
            }
            Err(_) => {
                self.integrations
                    .update_mqtt_runtime_state(
                        config.desired_revision,
                        None,
                        MqttRuntimeApplyState::Degraded,
                        Some("mqtt_rollback_failed"),
                        Some("MQTT configuration and rollback both failed"),
                        now_ms(),
                    )
                    .await?;
            }
        }
        Ok(())
    }

    fn activate(&self, candidate: ReadyRuntime) {
        self.publisher.replace_from(&candidate.publisher);
        if let Some(activate) = candidate.activate_commands {
            let _ = activate.send(());
        }
    }

    async fn connect_revision(
        &self,
        integration: &Integration,
        revision: i64,
        active: &mut Option<ActiveRuntime>,
    ) -> Result<ReadyRuntime, (&'static str, &'static str)> {
        let value = self
            .integrations
            .mqtt_runtime_revision(revision)
            .await
            .map_err(|_| ("load_revision", "lookup_failed"))?
            .ok_or(("load_revision", "revision_missing"))?;
        let client_config = self
            .client_config(&value)
            .await
            .map_err(|_| ("build_client", "client_config_failed"))?;
        let runtime =
            MqttRuntime::new(client_config).map_err(|_| ("build_client", "runtime_init_failed"))?;
        let publisher = runtime.publisher.clone();
        let child_cancel = CancellationToken::new();
        let task_cancel = child_cancel.clone();
        let (ready_tx, ready_rx) = oneshot::channel();
        let (task, activate_commands) = if integration.inbound_enabled {
            let mqtt = self
                .integrations
                .mqtt_config(&integration.integration_id)
                .await
                .map_err(|_| ("load_inbound", "lookup_failed"))?
                .ok_or(("load_inbound", "config_missing"))?;
            let policy = MqttCommandPolicy::new(
                crate::integration::model::MQTT_COMMAND_ACTIONS
                    .iter()
                    .copied()
                    .map(str::to_string),
                300_000,
            )
            .map_err(|_| ("load_inbound", "policy_invalid"))?;
            let command_ids = self.command_ids.clone();
            let executor = self.executor.clone();
            let integrations = self.integrations.clone();
            let (activate_tx, activate_rx) = oneshot::channel();
            let task = base::tokio::spawn(async move {
                runtime
                    .run_commands_with_ready(
                        vec![mqtt.command_topic],
                        policy,
                        command_ids,
                        executor,
                        integrations,
                        task_cancel,
                        Some(ready_tx),
                        Some(activate_rx),
                    )
                    .await
            });
            (task, Some(activate_tx))
        } else {
            (
                base::tokio::spawn(
                    async move { runtime.run_with_ready(task_cancel, ready_tx).await },
                ),
                None,
            )
        };
        *active = Some(ActiveRuntime {
            revision,
            cancel: child_cancel,
            task,
        });
        let reason = match base::tokio::time::timeout(Duration::from_secs(10), ready_rx).await {
            Ok(Ok(())) => {
                return Ok(ReadyRuntime {
                    publisher,
                    activate_commands,
                });
            }
            Ok(Err(_)) => "ready_channel_closed",
            Err(_) => "readiness_timeout",
        };
        stop_active(active).await;
        Err(("wait_ready", reason))
    }

    async fn client_config(&self, value: &MqttRuntimeRevision) -> GuardResult<MqttClientConfig> {
        let password = match value.password_ciphertext.as_deref() {
            Some(ciphertext) => Some(Secret::new(
                self.secrets
                    .as_ref()
                    .ok_or_else(|| {
                        GuardError::Conflict("integration master key is unavailable".to_string())
                    })?
                    .decrypt(ciphertext)
                    .await?,
            )),
            None => None,
        };
        Ok(MqttClientConfig {
            protocol_version: MqttProtocolVersion::parse(&value.protocol_version)?,
            client_id: value.client_id.clone(),
            host: value.broker.clone(),
            port: value.port,
            username: value.username.clone(),
            password,
            keep_alive: Duration::from_secs(30),
            request_capacity: 100,
            tls: value.tls,
            retry: base_rpc::RetryPolicy::default(),
        })
    }
}

async fn stop_active(active: &mut Option<ActiveRuntime>) {
    let Some(runtime) = active.as_mut() else {
        return;
    };
    runtime.cancel.cancel();
    if !matches!((&mut runtime.task).await, Ok(Ok(()))) {
        base::log::warn!(
            "MQTT runtime task ended with error: action=mqtt_runtime, stage=stop, outcome=failed, revision={}",
            runtime.revision
        );
    }
    *active = None;
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| {
            duration.as_millis().min(i64::MAX as u128) as i64
        })
}
