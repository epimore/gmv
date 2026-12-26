use std::collections::HashSet;
use std::sync::Arc;

use base::serde::Deserialize;
use base::serde_json::Value;
use parking_lot::Mutex;

use crate::core::{GuardError, GuardResult};
use crate::mqttc::mapping::{CommandAction, RoutedCommand};
use crate::store::InMemoryGuardStore;
#[cfg(feature = "db-mysql")]
use crate::store::mysql::MysqlStore;
use crate::store::persistent::IntegrationRepository;
#[cfg(feature = "db-sqlite")]
use crate::store::sqlite::SqliteStore;

pub(super) fn log_command_id(value: &str) -> &str {
    if (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-.:".contains(&byte))
    {
        value
    } else {
        "<redacted>"
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(crate = "base::serde", deny_unknown_fields)]
pub struct MqttCommand {
    #[serde(default)]
    pub integration_id: String,
    pub command_id: String,
    pub issued_at_ms: i64,
    pub expires_at_ms: i64,
    pub action: String,
    pub target: String,
    #[serde(default)]
    pub payload: Value,
}

#[derive(Debug, Clone)]
pub enum CommandIdRepository {
    Memory(InMemoryGuardStore),
    #[cfg(feature = "db-mysql")]
    Mysql(MysqlStore),
    #[cfg(feature = "db-sqlite")]
    Sqlite(SqliteStore),
}

impl From<InMemoryGuardStore> for CommandIdRepository {
    fn from(store: InMemoryGuardStore) -> Self {
        Self::Memory(store)
    }
}
#[cfg(feature = "db-mysql")]
impl From<MysqlStore> for CommandIdRepository {
    fn from(store: MysqlStore) -> Self {
        Self::Mysql(store)
    }
}
#[cfg(feature = "db-sqlite")]
impl From<SqliteStore> for CommandIdRepository {
    fn from(store: SqliteStore) -> Self {
        Self::Sqlite(store)
    }
}

impl CommandIdRepository {
    async fn claim(&self, command_id: &str, expires_at_ms: i64, now_ms: i64) -> GuardResult<bool> {
        match self {
            Self::Memory(store) => Ok(store.claim_command(command_id, expires_at_ms, now_ms)),
            #[cfg(feature = "db-mysql")]
            Self::Mysql(store) => store.claim_command(command_id, expires_at_ms, now_ms).await,
            #[cfg(feature = "db-sqlite")]
            Self::Sqlite(store) => store.claim_command(command_id, expires_at_ms, now_ms).await,
        }
    }

    async fn claim_mqtt(&self, command: &MqttCommand, now_ms: i64) -> GuardResult<bool> {
        let claimed = self
            .claim(&command.command_id, command.expires_at_ms, now_ms)
            .await?;
        if !claimed {
            return Ok(false);
        }
        match self {
            Self::Memory(_) => {}
            #[cfg(feature = "db-mysql")]
            Self::Mysql(store) => {
                store
                    .describe_claimed_command(
                        &command.command_id,
                        &command.integration_id,
                        &command.action,
                        now_ms,
                    )
                    .await?;
            }
            #[cfg(feature = "db-sqlite")]
            Self::Sqlite(store) => {
                store
                    .describe_claimed_command(
                        &command.command_id,
                        &command.integration_id,
                        &command.action,
                        now_ms,
                    )
                    .await?;
            }
        }
        Ok(true)
    }

    pub async fn complete(
        &self,
        command_id: &str,
        succeeded: bool,
        now_ms: i64,
    ) -> GuardResult<()> {
        let state = if succeeded { "SUCCEEDED" } else { "FAILED" };
        match self {
            Self::Memory(_) => Ok(()),
            #[cfg(feature = "db-mysql")]
            Self::Mysql(store) => store.complete_command(command_id, state, now_ms).await,
            #[cfg(feature = "db-sqlite")]
            Self::Sqlite(store) => store.complete_command(command_id, state, now_ms).await,
        }
    }
}

#[derive(Debug, Clone)]
pub struct MqttCommandPolicy {
    supported_actions: HashSet<String>,
    seen: Arc<Mutex<HashSet<String>>>,
    max_ttl_ms: i64,
}

impl MqttCommandPolicy {
    pub fn new(
        supported_actions: impl IntoIterator<Item = String>,
        max_ttl_ms: i64,
    ) -> GuardResult<Self> {
        if max_ttl_ms <= 0 {
            return Err(GuardError::InvalidConfig(
                "MQTT command max TTL must be positive".to_string(),
            ));
        }
        Ok(Self {
            supported_actions: supported_actions.into_iter().collect(),
            seen: Arc::new(Mutex::new(HashSet::new())),
            max_ttl_ms,
        })
    }

    pub fn decode(&self, payload: &[u8], now_ms: i64) -> GuardResult<Option<RoutedCommand>> {
        let (command, routed) = self.validate(payload, now_ms)?;
        let mut seen = self.seen.lock();
        if !seen.insert(command.command_id) {
            return Ok(None);
        }
        Ok(Some(routed))
    }

    pub async fn decode_with_repository(
        &self,
        payload: &[u8],
        now_ms: i64,
        repository: &CommandIdRepository,
    ) -> GuardResult<Option<RoutedCommand>> {
        let (command, routed) = self.validate(payload, now_ms)?;
        Self::claim_command(repository, &command, routed, now_ms).await
    }

    pub async fn decode_authorized_topic_with_repository(
        &self,
        topic: &str,
        payload: &[u8],
        now_ms: i64,
        repository: &CommandIdRepository,
        integrations: &IntegrationRepository,
    ) -> GuardResult<Option<RoutedCommand>> {
        let (command, mut routed) = match self.validate_command(payload, now_ms) {
            Ok(value) => value,
            Err(error) => {
                base::log::warn!(
                    "action=mqtt_command, stage=validation, outcome=rejected, reason=invalid_command"
                );
                return Err(error);
            }
        };
        if let Err(error) = integrations
            .authorize_mqtt_command(topic, &command.integration_id, &command.action, now_ms)
            .await
        {
            let command_id = log_command_id(&command.command_id);
            if matches!(&error, GuardError::InvalidIdentity(_)) {
                base::log::warn!(
                    "action=mqtt_command, stage=authorization, outcome=rejected, reason=not_authorized, command_id={command_id}"
                );
            } else {
                base::log::error!(
                    "action=mqtt_command, stage=authorization, outcome=failed, reason=lookup_failed, command_id={command_id}"
                );
            }
            return Err(error);
        }
        if command.action == "stream.output.create" && command.payload["output_type"] == "publish" {
            integrations
                .authorize_mqtt_command(
                    topic,
                    &command.integration_id,
                    "stream.publish.output",
                    now_ms,
                )
                .await?;
            let invalid = || GuardError::InvalidConfig("invalid publish output".into());
            let fields = routed.payload.as_object_mut().ok_or_else(invalid)?;
            fields.remove("output_type");
            if fields.contains_key("operation")
                || fields
                    .get("stream_id")
                    .is_some_and(|v| v != &command.target)
            {
                return Err(invalid());
            }
            fields.insert("operation".into(), "start".into());
            fields.insert("stream_id".into(), command.target.clone().into());
            routed.target = fields
                .remove("publish_id")
                .and_then(|v| v.as_str().map(str::to_owned))
                .ok_or_else(invalid)?;
            routed.action = CommandAction::Business("stream.publish.output");
        }
        Self::claim_command(repository, &command, routed, now_ms).await
    }

    async fn claim_command(
        repository: &CommandIdRepository,
        command: &MqttCommand,
        routed: RoutedCommand,
        now_ms: i64,
    ) -> GuardResult<Option<RoutedCommand>> {
        let command_id = log_command_id(&command.command_id);
        let claimed = repository.claim_mqtt(command, now_ms).await.inspect_err(|_| {
            base::log::error!("action=mqtt_command, stage=claim, outcome=failed, reason=claim_store_error, command_id={command_id}");
        })?;
        if !claimed {
            base::log::debug!(
                "action=mqtt_command, stage=claim, outcome=duplicate, command_id={command_id}, command_action={}",
                routed.action.as_str()
            );
            return Ok(None);
        }
        Ok(Some(routed))
    }

    fn validate(&self, payload: &[u8], now_ms: i64) -> GuardResult<(MqttCommand, RoutedCommand)> {
        let (command, routed) = self.validate_command(payload, now_ms)?;
        if !self.supported_actions.contains(&command.action) {
            return Err(GuardError::InvalidIdentity(
                "MQTT command action is unsupported".to_string(),
            ));
        }
        Ok((command, routed))
    }

    fn validate_command(
        &self,
        payload: &[u8],
        now_ms: i64,
    ) -> GuardResult<(MqttCommand, RoutedCommand)> {
        let command: MqttCommand = base::serde_json::from_slice(payload).map_err(|error| {
            GuardError::InvalidConfig(format!("invalid MQTT command JSON: {error}"))
        })?;
        if command.command_id.is_empty()
            || command.command_id.len() > 128
            || command.command_id.chars().any(char::is_whitespace)
            || command.target.is_empty()
        {
            return Err(GuardError::InvalidConfig(
                "MQTT command_id and target are invalid".to_string(),
            ));
        }
        if command.expires_at_ms < command.issued_at_ms
            || command.expires_at_ms.saturating_sub(command.issued_at_ms) > self.max_ttl_ms
            || now_ms > command.expires_at_ms
        {
            return Err(GuardError::InvalidConfig(
                "MQTT command TTL is invalid or expired".to_string(),
            ));
        }
        let action = CommandAction::parse(&command.action).ok_or_else(|| {
            GuardError::InvalidConfig("MQTT command action is unsupported".to_string())
        })?;
        let routed = RoutedCommand {
            command_id: command.command_id.clone(),
            integration_id: command.integration_id.clone(),
            expires_at_ms: command.expires_at_ms,
            action,
            target: command.target.clone(),
            payload: command.payload.clone(),
        };
        Ok((command, routed))
    }
}
