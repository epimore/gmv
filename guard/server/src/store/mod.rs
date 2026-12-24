pub mod capture;
pub mod command;
pub mod integration;
pub(crate) mod live_analysis;
pub mod migration;
pub mod model;
#[cfg(feature = "db-mysql")]
pub mod mysql;
pub mod persistent;
#[cfg(feature = "db-sqlite")]
pub mod sqlite;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use gmv_protocol::avai::v1::AiTaskState;
use parking_lot::RwLock;

use crate::core::{GuardError, GuardResult, LeaseState, RouteState};
use model::{
    BroadcastOperationRecord, EventRecord, LeaseRecord, NodeRecord, OutboxRecord, OutboxState,
    PlaybackTicketRecord, RouteRecord, StreamSessionOwnerRecord,
};

#[derive(Debug, Clone, Default)]
pub struct InMemoryGuardStore {
    pub(crate) captures: capture::CaptureService,
    pub(crate) live_analysis: Option<live_analysis::Repository>,
    inner: Arc<RwLock<StoreInner>>,
}

#[derive(Debug, Default)]
struct StoreInner {
    ai_states: HashMap<String, (AiTaskState, String)>,
    live_ai_requests: HashMap<String, crate::api::v2::control::LiveAiRequest>,
    live_ai_release: HashMap<String, &'static str>,
    nodes: HashMap<String, NodeRecord>,
    leases: HashMap<String, LeaseRecord>,
    routes: HashMap<String, RouteRecord>,
    events: HashMap<String, EventRecord>,
    idempotency_keys: HashSet<String>,
    outbox: HashMap<String, OutboxRecord>,
    command_ids: HashMap<String, i64>,
    integration_delivery_keys: HashMap<(String, String), i64>,
    playback_tickets: HashMap<String, PlaybackTicketRecord>,
    revoked_onvif_outputs: HashMap<(String, String), i64>,
    revoked_onvif_subscriptions: HashMap<(String, String), i64>,
    stream_session_owners: HashMap<String, StreamSessionOwnerRecord>,
    stream_input_owners: HashMap<String, StreamSessionOwnerRecord>,
    broadcast_operations: HashMap<String, BroadcastOperationRecord>,
}

impl InMemoryGuardStore {
    pub(crate) fn live_ai_request(
        &self,
        task_id: &str,
    ) -> Option<crate::api::v2::control::LiveAiRequest> {
        self.inner.read().live_ai_requests.get(task_id).cloned()
    }

    pub(crate) fn project_live_ai_request(
        &self,
        task_id: &str,
        request: crate::api::v2::control::LiveAiRequest,
    ) {
        self.inner
            .write()
            .live_ai_requests
            .insert(task_id.into(), request);
    }

    pub(crate) fn observe_live_ai_release(&self, task_id: &str, release: &'static str) {
        self.inner
            .write()
            .live_ai_release
            .insert(task_id.into(), release);
    }

    pub(crate) fn live_ai_release(&self, task_id: &str) -> Option<&'static str> {
        self.inner.read().live_ai_release.get(task_id).copied()
    }

    // A terminal AVAI observation closes the matching allocation under the same lock.
    pub(crate) fn observe_ai(
        &self,
        owner: &crate::core::NodeIdentity,
        route_id: &str,
        task_id: &str,
        state: AiTaskState,
        capability: &str,
    ) -> bool {
        let mut inner = self.inner.write();
        if owner.kind != crate::core::NodeKind::Avai
            || state == AiTaskState::Unspecified
            || !inner
                .nodes
                .get(&owner.node_id)
                .is_some_and(|node| &node.identity == owner)
            || !inner.routes.get(route_id).is_some_and(|r| {
                r.node_id == owner.node_id
                    && r.instance_id == owner.instance_id
                    && r.resource_id == task_id
            })
        {
            return false;
        }
        let (previous, name) = inner
            .ai_states
            .entry(route_id.to_owned())
            .or_insert((state, String::new()));
        if matches!(
            *previous,
            AiTaskState::Succeeded | AiTaskState::Failed | AiTaskState::Cancelled
        ) && *previous != state
        {
            return false;
        }
        if matches!(
            (*previous, state),
            (AiTaskState::Running, AiTaskState::Pending)
                | (
                    AiTaskState::Cancelling | AiTaskState::Releasing,
                    AiTaskState::Pending | AiTaskState::Running
                )
                | (AiTaskState::Releasing, AiTaskState::Cancelling)
        ) {
            return false;
        }
        *previous = state;
        if !capability.is_empty() {
            *name = capability.to_owned();
        }
        if matches!(
            state,
            AiTaskState::Succeeded | AiTaskState::Failed | AiTaskState::Cancelled
        ) {
            inner
                .routes
                .get_mut(route_id)
                .expect("validated route")
                .state = RouteState::Closed;
            for lease in inner.leases.values_mut().filter(|l| {
                l.route_id == route_id
                    && l.resource_id == task_id
                    && l.node_id == owner.node_id
                    && l.instance_id == owner.instance_id
                    && matches!(l.state, LeaseState::Allocated | LeaseState::Confirmed)
            }) {
                lease.state = LeaseState::Released;
            }
        }
        true
    }
    pub(crate) fn ai_observation(&self, route_id: &str) -> Option<(AiTaskState, String)> {
        self.inner.read().ai_states.get(route_id).cloned()
    }

    pub fn get_broadcast_operation(&self, broadcast_id: &str) -> Option<BroadcastOperationRecord> {
        self.inner
            .read()
            .broadcast_operations
            .get(broadcast_id)
            .cloned()
    }

    pub fn find_broadcast_operation_by_request(
        &self,
        operation_id: &str,
    ) -> Option<BroadcastOperationRecord> {
        self.inner
            .read()
            .broadcast_operations
            .values()
            .find(|operation| operation.operation_id == operation_id)
            .cloned()
    }

    pub fn upsert_broadcast_operation(&self, operation: BroadcastOperationRecord) {
        self.inner
            .write()
            .broadcast_operations
            .insert(operation.broadcast_id.clone(), operation);
    }

    pub fn broadcast_operations(&self) -> Vec<BroadcastOperationRecord> {
        self.inner
            .read()
            .broadcast_operations
            .values()
            .cloned()
            .collect()
    }

    pub fn upsert_node(&self, node: NodeRecord) {
        self.inner
            .write()
            .nodes
            .insert(node.identity.node_id.clone(), node);
    }

    pub fn get_node(&self, node_id: &str) -> Option<NodeRecord> {
        self.inner.read().nodes.get(node_id).cloned()
    }

    pub fn nodes(&self) -> Vec<NodeRecord> {
        self.inner.read().nodes.values().cloned().collect()
    }

    pub fn insert_lease(&self, lease: LeaseRecord) -> GuardResult<()> {
        let mut inner = self.inner.write();
        if inner.leases.contains_key(&lease.lease_id) {
            return Err(GuardError::Conflict(format!(
                "lease {} already exists",
                lease.lease_id
            )));
        }
        if !lease.idempotency_key.is_empty()
            && !inner.idempotency_keys.insert(lease.idempotency_key.clone())
        {
            return Err(GuardError::Conflict(format!(
                "idempotency key {} already exists",
                lease.idempotency_key
            )));
        }
        inner.leases.insert(lease.lease_id.clone(), lease);
        Ok(())
    }

    pub fn update_lease(&self, lease: LeaseRecord) -> GuardResult<()> {
        let mut inner = self.inner.write();
        if !inner.leases.contains_key(&lease.lease_id) {
            return Err(GuardError::NotFound(format!(
                "lease {} not found",
                lease.lease_id
            )));
        }
        if inner
            .ai_states
            .get(&lease.route_id)
            .is_some_and(|(state, _)| {
                matches!(
                    state,
                    AiTaskState::Succeeded | AiTaskState::Failed | AiTaskState::Cancelled
                )
            })
            && lease.state != LeaseState::Released
        {
            return Ok(());
        }
        inner.leases.insert(lease.lease_id.clone(), lease);
        Ok(())
    }

    pub fn get_lease(&self, lease_id: &str) -> Option<LeaseRecord> {
        self.inner.read().leases.get(lease_id).cloned()
    }

    pub fn leases(&self) -> Vec<LeaseRecord> {
        self.inner.read().leases.values().cloned().collect()
    }

    pub fn upsert_route(&self, route: RouteRecord) {
        let mut inner = self.inner.write();
        if inner
            .ai_states
            .get(&route.route_id)
            .is_some_and(|(state, _)| {
                matches!(
                    state,
                    AiTaskState::Succeeded | AiTaskState::Failed | AiTaskState::Cancelled
                )
            })
        {
            return;
        }
        inner.routes.insert(route.route_id.clone(), route);
    }

    pub fn get_route(&self, route_id: &str) -> Option<RouteRecord> {
        self.inner.read().routes.get(route_id).cloned()
    }

    pub fn routes(&self) -> Vec<RouteRecord> {
        self.inner.read().routes.values().cloned().collect()
    }

    pub fn resolve_active_allocation(
        &self,
        resource_id: &str,
    ) -> GuardResult<Option<(LeaseRecord, RouteRecord)>> {
        let inner = self.inner.read();
        let known = inner
            .leases
            .values()
            .filter(|lease| lease.resource_id == resource_id)
            .collect::<Vec<_>>();
        let active = known
            .iter()
            .filter(|lease| matches!(lease.state, LeaseState::Allocated | LeaseState::Confirmed))
            .filter_map(|lease| {
                let route = inner.routes.get(&lease.route_id)?;
                (route.resource_id == resource_id
                    && route.node_id == lease.node_id
                    && route.instance_id == lease.instance_id
                    && matches!(route.state, RouteState::Allocated | RouteState::Running))
                .then_some(((*lease).clone(), route.clone()))
            })
            .collect::<Vec<_>>();

        match active.as_slice() {
            [] if known.is_empty()
                && !inner
                    .routes
                    .values()
                    .any(|route| route.resource_id == resource_id) =>
            {
                Ok(None)
            }
            [] => Err(GuardError::Conflict(format!(
                "resource {resource_id} has no consistent active allocation"
            ))),
            [allocation] => Ok(Some(allocation.clone())),
            _ => Err(GuardError::Conflict(format!(
                "resource {resource_id} has multiple active allocations"
            ))),
        }
    }

    pub fn upsert_playback_ticket(&self, ticket: PlaybackTicketRecord) {
        self.inner
            .write()
            .playback_tickets
            .insert(ticket.token.clone(), ticket);
    }

    pub fn insert_onvif_playback_ticket(&self, ticket: PlaybackTicketRecord, now: i64) -> bool {
        let mut inner = self.inner.write();
        inner
            .revoked_onvif_subscriptions
            .retain(|_, expires| *expires > now);
        inner
            .revoked_onvif_outputs
            .retain(|_, expires| *expires > now);
        if ticket.expires_at_ms <= now
            || inner
                .revoked_onvif_outputs
                .contains_key(&(ticket.stream_id.clone(), ticket.output_id.clone()))
            || inner
                .revoked_onvif_subscriptions
                .contains_key(&(ticket.stream_id.clone(), ticket.subscription_id.clone()))
        {
            return false;
        }
        inner.playback_tickets.insert(ticket.token.clone(), ticket);
        true
    }

    pub(crate) fn revoke_onvif_output_tickets(&self, stream_id: &str, output_id: &str, now: i64) {
        let mut inner = self.inner.write();
        // A create RPC may have completed before close, with ticket issuance still pending.
        inner
            .revoked_onvif_outputs
            .retain(|_, expires| *expires > now);
        inner
            .revoked_onvif_outputs
            .insert((stream_id.to_owned(), output_id.to_owned()), now + 120_000);
        inner
            .playback_tickets
            .retain(|_, ticket| ticket.stream_id != stream_id || ticket.output_id != output_id);
    }

    pub fn revoke_onvif_subscription_tickets(
        &self,
        stream_id: &str,
        subscription_id: &str,
        now: i64,
    ) {
        let mut inner = self.inner.write();
        inner
            .revoked_onvif_subscriptions
            .retain(|_, expires| *expires > now);
        inner.revoked_onvif_subscriptions.insert(
            (stream_id.to_owned(), subscription_id.to_owned()),
            now + 120_000,
        );
        inner.playback_tickets.retain(|_, ticket| {
            ticket.stream_id != stream_id || ticket.subscription_id != subscription_id
        });
    }

    pub fn get_playback_ticket(&self, token: &str) -> Option<PlaybackTicketRecord> {
        self.inner.read().playback_tickets.get(token).cloned()
    }

    pub fn integration_playback_tickets_expiring_before(
        &self,
        now_ms: i64,
        before_ms: i64,
    ) -> Vec<PlaybackTicketRecord> {
        self.inner
            .read()
            .playback_tickets
            .values()
            .filter(|ticket| {
                ticket.username.starts_with("integration:")
                    && ticket.expires_at_ms > now_ms
                    && ticket.expires_at_ms <= before_ms
            })
            .cloned()
            .collect()
    }

    pub fn find_playback_control_ticket(
        &self,
        playback_id: &str,
        stream_id: &str,
    ) -> Option<PlaybackTicketRecord> {
        self.inner
            .read()
            .playback_tickets
            .values()
            .find(|ticket| ticket.playback_id == playback_id && ticket.stream_id == stream_id)
            .cloned()
    }

    pub fn playback_tickets_for_subscription(
        &self,
        stream_id: &str,
        subscription_id: &str,
    ) -> Vec<PlaybackTicketRecord> {
        self.inner
            .read()
            .playback_tickets
            .values()
            .filter(|ticket| {
                ticket.stream_id == stream_id && ticket.subscription_id == subscription_id
            })
            .cloned()
            .collect()
    }

    pub fn has_playback_ticket_for_stream(&self, stream_id: &str, now_ms: i64) -> bool {
        self.inner.read().playback_tickets.values().any(|ticket| {
            ticket.stream_id == stream_id
                && ticket.expires_at_ms > now_ms
                && (!ticket.playback_id.is_empty()
                    || ticket.playback_start_time_sec > 0
                    || ticket.playback_end_time_sec > 0)
        })
    }

    pub fn update_playback_expiry(
        &self,
        token: &str,
        now: i64,
        expires: i64,
        cap_to_hold: bool,
    ) -> bool {
        let mut inner = self.inner.write();
        let Some(ticket) = inner.playback_tickets.get_mut(token) else {
            return false;
        };
        if ticket.expires_at_ms <= now {
            return false;
        }
        ticket.expires_at_ms = if cap_to_hold {
            expires.min(ticket.absolute_expires_at_ms)
        } else {
            expires
        };
        ticket.expires_at_ms > now
    }

    pub fn update_onvif_ticket_hold(
        &self,
        stream_id: &str,
        subscription_id: &str,
        now: i64,
        expires: i64,
    ) {
        let mut inner = self.inner.write();
        for ticket in inner.playback_tickets.values_mut().filter(|ticket| {
            ticket.stream_id == stream_id
                && ticket.subscription_id == subscription_id
                && ticket.expires_at_ms > now
        }) {
            ticket.expires_at_ms = ticket.expires_at_ms.max(expires);
            ticket.absolute_expires_at_ms = ticket.absolute_expires_at_ms.max(expires);
        }
    }

    pub fn revoke_playback_token(&self, token: &str) {
        self.inner.write().playback_tickets.remove(token);
    }

    pub fn revoke_playback_tickets_for_stream(&self, stream_id: &str) -> usize {
        let mut inner = self.inner.write();
        let before = inner.playback_tickets.len();
        inner
            .playback_tickets
            .retain(|_, ticket| ticket.stream_id != stream_id);
        before - inner.playback_tickets.len()
    }

    pub fn revoke_playback_tickets_for_output(&self, stream_id: &str, output_id: &str) -> usize {
        let mut inner = self.inner.write();
        let before = inner.playback_tickets.len();
        inner
            .playback_tickets
            .retain(|_, ticket| ticket.stream_id != stream_id || ticket.output_id != output_id);
        before - inner.playback_tickets.len()
    }

    pub fn revoke_playback_tickets_for_subscription(
        &self,
        stream_id: &str,
        subscription_id: &str,
    ) -> usize {
        let mut inner = self.inner.write();
        let before = inner.playback_tickets.len();
        inner.playback_tickets.retain(|_, ticket| {
            ticket.stream_id != stream_id || ticket.subscription_id != subscription_id
        });
        before - inner.playback_tickets.len()
    }

    pub fn upsert_stream_session_owner(&self, owner: StreamSessionOwnerRecord) {
        let mut inner = self.inner.write();
        if !owner.input_key.is_empty() {
            inner
                .stream_input_owners
                .insert(owner.input_key.clone(), owner.clone());
        }
        inner
            .stream_session_owners
            .insert(owner.stream_id.clone(), owner);
    }

    pub fn get_stream_session_owner(&self, stream_id: &str) -> Option<StreamSessionOwnerRecord> {
        self.inner
            .read()
            .stream_session_owners
            .get(stream_id)
            .cloned()
    }

    pub fn get_stream_session_owner_by_input(
        &self,
        input_key: &str,
    ) -> Option<StreamSessionOwnerRecord> {
        self.inner
            .read()
            .stream_input_owners
            .get(input_key)
            .cloned()
    }

    pub fn claim_stream_input_owner(
        &self,
        input_key: &str,
        candidate: StreamSessionOwnerRecord,
    ) -> StreamSessionOwnerRecord {
        self.inner
            .write()
            .stream_input_owners
            .entry(input_key.to_string())
            .or_insert(candidate)
            .clone()
    }

    pub fn replace_inactive_stream_input_owner(
        &self,
        input_key: &str,
        candidate: StreamSessionOwnerRecord,
    ) -> StreamSessionOwnerRecord {
        let mut inner = self.inner.write();
        let owner = inner
            .stream_input_owners
            .entry(input_key.to_string())
            .or_insert_with(|| candidate.clone());
        if owner.stream_id.is_empty() {
            *owner = candidate;
        }
        owner.clone()
    }

    pub fn remove_stream_session_owner(&self, stream_id: &str) {
        let mut inner = self.inner.write();
        if let Some(owner) = inner.stream_session_owners.remove(stream_id)
            && !owner.input_key.is_empty()
            && let Some(current) = inner.stream_input_owners.get_mut(&owner.input_key)
            && current.stream_id == stream_id
        {
            current.stream_id.clear();
        }
    }

    pub fn insert_event_once(&self, event: EventRecord) -> GuardResult<bool> {
        let mut inner = self.inner.write();
        if inner.events.contains_key(&event.event_id) {
            return Ok(false);
        }
        inner.events.insert(event.event_id.clone(), event);
        Ok(true)
    }

    pub fn remove_event(&self, event_id: &str) {
        self.inner.write().events.remove(event_id);
    }

    pub fn insert_event_with_outbox(
        &self,
        event: EventRecord,
        records: Vec<OutboxRecord>,
    ) -> GuardResult<bool> {
        let mut inner = self.inner.write();
        if inner.events.contains_key(&event.event_id) {
            return Ok(false);
        }
        if records.iter().any(|record| {
            record.event_id != event.event_id
                || record.outbox_id.is_empty()
                || record.destination.is_empty()
                || inner.outbox.contains_key(&record.outbox_id)
        }) {
            return Err(GuardError::Conflict(
                "invalid or duplicate outbox record".to_string(),
            ));
        }
        inner.events.insert(event.event_id.clone(), event);
        for record in records {
            inner.outbox.insert(record.outbox_id.clone(), record);
        }
        Ok(true)
    }

    pub fn insert_outbox_records(&self, records: Vec<OutboxRecord>) -> GuardResult<()> {
        let mut inner = self.inner.write();
        for record in &records {
            if record.outbox_id.is_empty()
                || record.destination.is_empty()
                || inner.outbox.contains_key(&record.outbox_id)
            {
                return Err(GuardError::Conflict(
                    "invalid or duplicate outbox record".to_string(),
                ));
            }
        }
        for record in records {
            inner.outbox.insert(record.outbox_id.clone(), record);
        }
        Ok(())
    }

    pub fn insert_mapped_outbox_records(&self, records: Vec<OutboxRecord>) -> GuardResult<()> {
        let mut inner = self.inner.write();
        let now_ms = records
            .iter()
            .map(|record| record.created_at_ms)
            .max()
            .unwrap_or_default();
        inner
            .integration_delivery_keys
            .retain(|_, expires_at_ms| *expires_at_ms > now_ms);
        for record in records {
            if record.outbox_id.is_empty()
                || record.event_id.is_empty()
                || record.mapping_id.is_empty()
                || record.destination.is_empty()
            {
                return Err(GuardError::InvalidConfig(
                    "invalid mapped outbox record".to_string(),
                ));
            }
            let key = (record.event_id.clone(), record.mapping_id.clone());
            let expires_at_ms = record
                .expires_at_ms
                .unwrap_or_else(|| record.created_at_ms.saturating_add(259_200_000));
            if inner
                .integration_delivery_keys
                .insert(key, expires_at_ms)
                .is_none()
            {
                inner.outbox.insert(record.outbox_id.clone(), record);
            }
        }
        Ok(())
    }

    pub fn get_outbox(&self, outbox_id: &str) -> Option<OutboxRecord> {
        self.inner.read().outbox.get(outbox_id).cloned()
    }

    pub fn remove_outbox(&self, outbox_id: &str) -> bool {
        self.inner.write().outbox.remove(outbox_id).is_some()
    }

    pub fn cleanup_dead_outbox(&self, older_than_ms: i64, max_per_integration: usize) -> usize {
        let mut inner = self.inner.write();
        let before = inner.outbox.len();
        inner.outbox.retain(|_, record| {
            record.state != OutboxState::Dead || record.updated_at_ms > older_than_ms
        });
        let mut by_integration = HashMap::<String, Vec<(String, i64)>>::new();
        for record in inner
            .outbox
            .values()
            .filter(|record| record.state == OutboxState::Dead)
        {
            by_integration
                .entry(record.integration_id.clone())
                .or_default()
                .push((record.outbox_id.clone(), record.updated_at_ms));
        }
        for records in by_integration.values_mut() {
            records.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
            for (outbox_id, _) in records.iter().skip(max_per_integration) {
                inner.outbox.remove(outbox_id);
            }
        }
        before.saturating_sub(inner.outbox.len())
    }

    pub fn due_outbox(&self, now_ms: i64, limit: usize) -> Vec<OutboxRecord> {
        let mut records = self
            .inner
            .read()
            .outbox
            .values()
            .filter(|record| {
                matches!(record.state, OutboxState::Pending | OutboxState::RetryWait)
                    && record.next_attempt_at_ms <= now_ms
            })
            .cloned()
            .collect::<Vec<_>>();
        records.sort_by(|left, right| {
            left.next_attempt_at_ms
                .cmp(&right.next_attempt_at_ms)
                .then_with(|| left.outbox_id.cmp(&right.outbox_id))
        });
        records.truncate(limit);
        records
    }

    pub fn update_outbox(&self, record: OutboxRecord) -> GuardResult<()> {
        let mut inner = self.inner.write();
        if !inner.outbox.contains_key(&record.outbox_id) {
            return Err(GuardError::NotFound(format!(
                "outbox {} not found",
                record.outbox_id
            )));
        }
        inner.outbox.insert(record.outbox_id.clone(), record);
        Ok(())
    }

    pub fn outbox_records(&self, limit: usize) -> Vec<OutboxRecord> {
        let mut records = self
            .inner
            .read()
            .outbox
            .values()
            .cloned()
            .collect::<Vec<_>>();
        records.sort_by(|left, right| {
            right
                .created_at_ms
                .cmp(&left.created_at_ms)
                .then_with(|| left.outbox_id.cmp(&right.outbox_id))
        });
        records.truncate(limit);
        records
    }

    pub fn claim_command(&self, command_id: &str, expires_at_ms: i64, now_ms: i64) -> bool {
        let mut inner = self.inner.write();
        inner.command_ids.retain(|_, expires| *expires >= now_ms);
        if inner.command_ids.contains_key(command_id) {
            return false;
        }
        inner
            .command_ids
            .insert(command_id.to_string(), expires_at_ms);
        true
    }

    pub fn recover_stale_sending(&self, stale_before_ms: i64, now_ms: i64) -> usize {
        let mut inner = self.inner.write();
        let mut recovered = 0;
        for record in inner.outbox.values_mut() {
            if record.state == OutboxState::Sending && record.updated_at_ms <= stale_before_ms {
                record.state = OutboxState::RetryWait;
                record.next_attempt_at_ms = now_ms;
                record.last_error = Some("delivery interrupted before completion".to_string());
                record.updated_at_ms = now_ms;
                recovered += 1;
            }
        }
        recovered
    }

    pub fn retry_dead_outbox(&self, outbox_id: &str, now_ms: i64) -> GuardResult<OutboxRecord> {
        let mut inner = self.inner.write();
        let record = inner
            .outbox
            .get_mut(outbox_id)
            .ok_or_else(|| GuardError::NotFound(format!("outbox {outbox_id}")))?;
        if record.state != OutboxState::Dead {
            return Err(GuardError::Conflict(format!(
                "outbox {outbox_id} is not dead"
            )));
        }
        record.state = OutboxState::Pending;
        record.attempts = 0;
        record.next_attempt_at_ms = now_ms;
        record.last_error = None;
        record.updated_at_ms = now_ms;
        Ok(record.clone())
    }

    pub fn events_after(&self, after_id: Option<&str>, limit: usize) -> Vec<EventRecord> {
        let mut events = self
            .inner
            .read()
            .events
            .values()
            .filter(|event| after_id.is_none_or(|cursor| event.event_id.as_str() > cursor))
            .cloned()
            .collect::<Vec<_>>();
        events.sort_by(|left, right| left.event_id.cmp(&right.event_id));
        events.truncate(limit);
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::Role;

    fn playback_ticket(token: &str, playback_id: &str, expires_at_ms: i64) -> PlaybackTicketRecord {
        PlaybackTicketRecord {
            token: token.to_string(),
            stream_id: "stream-a".to_string(),
            playback_id: playback_id.to_string(),
            playback_start_time_sec: 0,
            playback_end_time_sec: 0,
            output_id: String::new(),
            subscription_id: String::new(),
            lease_id: String::new(),
            route_id: String::new(),
            username: String::new(),
            ui_session_token: String::new(),
            required_role: Role::Viewer,
            issued_at_ms: 0,
            expires_at_ms,
            absolute_expires_at_ms: i64::MAX,
            renewal_count: 0,
        }
    }

    #[test]
    fn closing_output_blocks_late_tickets_but_allows_reopened_output() {
        let store = InMemoryGuardStore::default();
        let mut ticket = playback_ticket("viewer", "", 45_000);
        ticket.subscription_id = "hold".into();
        ticket.output_id = "first".into();
        assert!(store.insert_onvif_playback_ticket(ticket.clone(), 100));
        store.revoke_onvif_output_tickets("stream-a", "first", 200);
        assert!(store.get_playback_ticket("viewer").is_none());
        assert!(!store.insert_onvif_playback_ticket(ticket.clone(), 300));
        ticket.output_id = "second".into();
        assert!(store.insert_onvif_playback_ticket(ticket.clone(), 400));
        store.revoke_onvif_output_tickets("stream-a", "first", 500);
        assert!(store.get_playback_ticket("viewer").is_some());
        store.revoke_onvif_subscription_tickets("stream-a", "hold", 600);
        assert!(!store.insert_onvif_playback_ticket(ticket, 700));
    }

    #[test]
    fn live_access_ticket_does_not_mark_stream_as_playback() {
        let store = InMemoryGuardStore::default();
        store.upsert_playback_ticket(playback_ticket("live-token", "", 2_000));
        assert!(!store.has_playback_ticket_for_stream("stream-a", 1_000));

        store.upsert_playback_ticket(playback_ticket("playback-token", "playback-a", 2_000));
        assert!(store.has_playback_ticket_for_stream("stream-a", 1_000));
        assert!(!store.has_playback_ticket_for_stream("stream-a", 2_000));
    }

    #[test]
    fn active_allocation_is_resolved_by_lease_route_identity_not_map_order() {
        let store = InMemoryGuardStore::default();
        for (suffix, lease_state, route_state) in [
            ("old", LeaseState::Released, RouteState::Closed),
            ("current", LeaseState::Confirmed, RouteState::Running),
        ] {
            store
                .insert_lease(LeaseRecord {
                    lease_id: format!("lease-{suffix}"),
                    route_id: format!("route-{suffix}"),
                    resource_id: "stream-a".to_string(),
                    stream_type: "live".to_string(),
                    node_id: "stream-node".to_string(),
                    instance_id: "stream-instance".to_string(),
                    idempotency_key: format!("operation-{suffix}"),
                    constraints: HashMap::new(),
                    endpoints: Vec::new(),
                    state: lease_state,
                    expires_at_ms: i64::MAX,
                })
                .unwrap();
            store.upsert_route(RouteRecord {
                route_id: format!("route-{suffix}"),
                resource_id: "stream-a".to_string(),
                node_id: "stream-node".to_string(),
                instance_id: "stream-instance".to_string(),
                state: route_state,
                desired_generation: 1,
                observed_generation: 1,
                observed_sequence: 1,
            });
        }

        let (lease, route) = store
            .resolve_active_allocation("stream-a")
            .unwrap()
            .unwrap();
        assert_eq!(lease.lease_id, "lease-current");
        assert_eq!(route.route_id, "route-current");
    }
}
