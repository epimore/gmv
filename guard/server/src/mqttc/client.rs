use std::time::Duration;

use base::tokio::sync::{mpsc, oneshot};
use base::tokio_util::sync::CancellationToken;
use base_rpc::RetryPolicy;

use crate::auth::Secret;
use crate::core::{GuardError, GuardResult};
use crate::mqttc::executor::MqttCommandExecutor;
use crate::mqttc::publisher::MqttPublisher;
use crate::mqttc::subscriber::{CommandIdRepository, MqttCommandPolicy, log_command_id};
use crate::store::persistent::IntegrationRepository;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MqttProtocolVersion {
    V3,
    V5,
}

impl MqttProtocolVersion {
    pub fn parse(value: &str) -> GuardResult<Self> {
        match value {
            "v3" => Ok(Self::V3),
            "v5" => Ok(Self::V5),
            _ => Err(GuardError::InvalidConfig(
                "MQTT protocol version must be v3 or v5".to_string(),
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::V3 => "v3",
            Self::V5 => "v5",
        }
    }
}

#[derive(Debug, Clone)]
pub struct MqttClientConfig {
    pub protocol_version: MqttProtocolVersion,
    pub client_id: String,
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    pub password: Option<Secret>,
    pub keep_alive: Duration,
    pub request_capacity: usize,
    pub tls: bool,
    pub retry: RetryPolicy,
}

impl MqttClientConfig {
    pub fn validate(&self) -> GuardResult<()> {
        if self.client_id.is_empty() || self.host.is_empty() || self.port == 0 {
            return Err(GuardError::InvalidConfig(
                "MQTT client_id, host, and port are required".to_string(),
            ));
        }
        if self.request_capacity == 0 || self.keep_alive.is_zero() {
            return Err(GuardError::InvalidConfig(
                "MQTT request capacity and keep alive must be positive".to_string(),
            ));
        }
        if self.username.is_some() != self.password.is_some() {
            return Err(GuardError::InvalidConfig(
                "MQTT username and password must be configured together".to_string(),
            ));
        }
        Ok(())
    }

    fn common(&self) -> base_mqtt::MqttClientConfig {
        base_mqtt::MqttClientConfig {
            protocol_version: match self.protocol_version {
                MqttProtocolVersion::V3 => base_mqtt::MqttProtocolVersion::V3,
                MqttProtocolVersion::V5 => base_mqtt::MqttProtocolVersion::V5,
            },
            client_id: self.client_id.clone(),
            host: self.host.clone(),
            port: self.port,
            username: self.username.clone(),
            password: self
                .password
                .as_ref()
                .map(|password| password.expose().to_string()),
            keep_alive: self.keep_alive,
            request_capacity: self.request_capacity,
            clean_start: true,
            session_expiry: None,
            tls: self.tls.then_some(base_mqtt::MqttTlsConfig {
                ca_certificate_path: None,
                client_certificate_path: None,
                client_private_key_path: None,
            }),
            last_will: None,
            reconnect: base_mqtt::MqttReconnectPolicy {
                initial_delay: self.retry.initial_delay,
                max_delay: self.retry.max_delay,
                multiplier: self.retry.multiplier,
                jitter_ratio: self.retry.jitter_ratio,
                max_attempts: self.retry.max_attempts,
            },
        }
    }
}

pub struct MqttRuntime {
    runtime: Option<base_mqtt::MqttRuntime>,
    pub publisher: MqttPublisher,
    rtc_transport: bool,
}

impl MqttRuntime {
    pub fn new(config: MqttClientConfig) -> GuardResult<Self> {
        config.validate()?;
        let runtime = base_mqtt::MqttRuntime::new(config.common(), Vec::new())
            .map_err(|error| GuardError::InvalidConfig(error.to_string()))?;
        let publisher = MqttPublisher::new(runtime.publisher(), config.retry);
        Ok(Self {
            runtime: Some(runtime),
            rtc_transport: config.tls
                || config
                    .host
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback()),
            publisher,
        })
    }

    pub async fn run(self, cancel: CancellationToken) -> GuardResult<()> {
        self.run_loop(cancel, None, None, None).await
    }

    pub async fn run_with_ready(
        self,
        cancel: CancellationToken,
        ready: oneshot::Sender<()>,
    ) -> GuardResult<()> {
        self.run_loop(cancel, None, Some(ready), None).await
    }

    pub async fn run_commands(
        self,
        topics: Vec<String>,
        policy: MqttCommandPolicy,
        repository: CommandIdRepository,
        executor: MqttCommandExecutor,
        integrations: IntegrationRepository,
        cancel: CancellationToken,
    ) -> GuardResult<()> {
        self.run_commands_with_ready(
            topics,
            policy,
            repository,
            executor,
            integrations,
            cancel,
            None,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn run_commands_with_ready(
        mut self,
        topics: Vec<String>,
        policy: MqttCommandPolicy,
        repository: CommandIdRepository,
        executor: MqttCommandExecutor,
        integrations: IntegrationRepository,
        cancel: CancellationToken,
        ready: Option<oneshot::Sender<()>>,
        activate: Option<oneshot::Receiver<()>>,
    ) -> GuardResult<()> {
        if topics.is_empty() {
            return Err(GuardError::InvalidConfig(
                "MQTT subscribe_topics is required when command subscription is enabled"
                    .to_string(),
            ));
        }
        let mut topics = topics;
        let rtc_topics: Vec<_> = if self.rtc_transport && executor.rtc_enabled() {
            topics
                .iter()
                .filter(|t| !t.contains(['+', '#']))
                .map(|t| format!("{t}/rtc"))
                .collect()
        } else {
            Vec::new()
        };
        topics.extend(rtc_topics.iter().cloned());
        let publisher = self.publisher.clone();
        let subscriptions = topics
            .into_iter()
            .map(|topic_filter| base_mqtt::MqttSubscription {
                topic_filter,
                qos: base_mqtt::MqttQos::AtLeastOnce,
            })
            .collect();
        self.runtime
            .as_mut()
            .expect("Guard MQTT runtime is initialized")
            .set_subscriptions(subscriptions)
            .map_err(|error| GuardError::InvalidConfig(error.to_string()))?;
        self.run_loop(
            cancel,
            Some(CommandRuntime {
                rtc_topics,
                publisher,
                policy,
                repository,
                executor,
                integrations,
            }),
            ready,
            activate,
        )
        .await
    }

    async fn run_loop(
        mut self,
        cancel: CancellationToken,
        mut commands: Option<CommandRuntime>,
        mut ready: Option<oneshot::Sender<()>>,
        mut activate: Option<oneshot::Receiver<()>>,
    ) -> GuardResult<()> {
        let runtime = self
            .runtime
            .take()
            .expect("Guard MQTT runtime is initialized");
        let (events_tx, mut events_rx) = mpsc::channel(256);
        let driver_cancel = cancel.child_token();
        let driver = runtime.run(driver_cancel.clone(), events_tx);
        let stop_on_disconnect = ready.is_some();
        let consumer = async move {
            loop {
                base::tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    event = events_rx.recv() => match event {
                        Some(base_mqtt::MqttEvent::Connected) => {
                            if let Some(ready) = ready.take() {
                                let _ = ready.send(());
                            }
                        }
                        Some(base_mqtt::MqttEvent::Disconnected(_)) if stop_on_disconnect => break,
                        Some(base_mqtt::MqttEvent::Disconnected(_)) => {
                            base::log::warn!("MQTT runtime disconnected");
                        }
                        Some(base_mqtt::MqttEvent::Publish { topic, payload, retain }) => {
                            if let Some(activate) = activate.take() {
                                base::tokio::select! {
                                    biased;
                                    _ = cancel.cancelled() => break,
                                    result = activate => if result.is_err() { break; },
                                }
                            }
                            if let Some(commands) = commands.as_mut() {
                                if commands.rtc_topics.contains(&topic) {
                                    if !retain && payload.len() <= 80 * 1024 {
                                        commands.executor.signal(&commands.integrations, &commands.publisher, &topic, &payload).await;
                                    }
                                } else {
                                    commands.handle(&topic, &payload).await;
                                }
                            }
                        }
                        None => break,
                    }
                }
            }
            driver_cancel.cancel();
        };
        let (result, ()) = base::tokio::join!(driver, consumer);
        result.map_err(|_| GuardError::Conflict("MQTT event loop failed".to_string()))
    }
}

struct CommandRuntime {
    rtc_topics: Vec<String>,
    publisher: MqttPublisher,
    policy: MqttCommandPolicy,
    repository: CommandIdRepository,
    executor: MqttCommandExecutor,
    integrations: IntegrationRepository,
}

impl CommandRuntime {
    async fn handle(&mut self, topic: &str, payload: &[u8]) {
        let now_ms = now_ms();
        let Ok(Some(command)) = self
            .policy
            .decode_authorized_topic_with_repository(
                topic,
                payload,
                now_ms,
                &self.repository,
                &self.integrations,
            )
            .await
        else {
            return;
        };
        let command_id = command.command_id.clone();
        let log_id = log_command_id(&command_id);
        base::log::info!(
            "action=mqtt_command, stage=claim, outcome=accepted, command_id={log_id}, command_action={}, payload_bytes={}",
            command.action.as_str(),
            payload.len()
        );
        let result = self.executor.execute(command).await;
        if result.is_err() {
            base::log::warn!(
                "action=mqtt_command, stage=execute, outcome=failed, reason=executor_error, command_id={log_id}"
            );
        }
        if self
            .repository
            .complete(&command_id, result.is_ok(), now_ms)
            .await
            .is_err()
        {
            let executor_result = if result.is_ok() { "ok" } else { "err" };
            base::log::error!(
                "action=mqtt_command, stage=complete, outcome=failed, reason=claim_state_write_failed, command_id={log_id}, executor_result={executor_result}"
            );
        }
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| {
            duration.as_millis().min(i64::MAX as u128) as i64
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_log_identity_is_bounded_and_cannot_inject_fields() {
        assert_eq!(log_command_id("cmd:01.ab-2_3"), "cmd:01.ab-2_3");
        for invalid in ["", "cmd,reason=ok", "cmd\n", "a/b", &"x".repeat(129)] {
            assert_eq!(log_command_id(invalid), "<redacted>");
        }
    }

    #[test]
    fn mqtt_protocol_version_is_explicit() {
        assert_eq!(MqttProtocolVersion::parse("v3").unwrap().as_str(), "v3");
        assert_eq!(MqttProtocolVersion::parse("v5").unwrap().as_str(), "v5");
        assert!(MqttProtocolVersion::parse("v4").is_err());
    }
}
