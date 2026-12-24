use super::*;
use crate::core::NodeIdentity;
use gmv_protocol::guard::v1::NodeEvent;
use gmv_protocol::stream::v1::{RtcOutputSnapshot, RtcSnapshot, RtcTransportEvent};
use prost::Message;

pub(super) async fn read_snapshot(
    cfg: &RpcChannelConfig,
    instance: &str,
    stream: &str,
) -> Option<RtcSnapshot> {
    base::tokio::time::timeout(std::time::Duration::from_secs(2), async {
        let channel = base_rpc::connect_channel(cfg).await.ok()?;
        RtcPreviewClient::new(channel)
            .snapshot(RtcSnapshotRequest {
                stream_instance_id: instance.to_owned(),
                stream_id: stream.to_owned(),
            })
            .await
            .ok()
            .map(|s| s.into_inner())
    })
    .await
    .ok()
    .flatten()
}

#[derive(Default)]
pub(super) struct Timeline {
    pub(super) events: Vec<Value>,
    pub(super) seq: u64,
    pub(super) closed: bool,
    pub(super) gap: bool,
    pub(super) reconciled_at: Option<i64>,
    generation: u64,
}

impl Timeline {
    fn observe(&mut self, topic: &str, output: &RtcOutputSnapshot, event: &RtcTransportEvent) {
        if self.closed || output.event_sequence <= self.seq || output.negotiation < self.generation
        {
            return;
        }
        self.gap |= output.event_sequence != self.seq + 1;
        self.seq = output.event_sequence;
        self.generation = output.negotiation;
        self.closed = topic == "webrtc.closed";
        if self.events.len() == 32 {
            self.events.remove(0);
            self.gap = true;
        }
        self.events.push(
            json!({"at":output.observed_at_ms, "sequence":self.seq, "generation":self.generation,
            "topic":topic, "rtt_ms":event.rtt_ms, "loss_per_mille":event.loss_per_mille,
            "media_bytes":event.media_bytes}),
        );
    }

    fn reconcile(&mut self, output: &RtcOutputSnapshot) {
        if self.closed || output.negotiation < self.generation || output.event_sequence < self.seq {
            return;
        }
        self.gap |= output.event_sequence > self.seq;
        self.seq = output.event_sequence;
        self.generation = output.negotiation;
        self.reconciled_at = Some(output.observed_at_ms);
    }
}

impl Dispatch {
    pub(crate) fn observe_event(
        &self,
        store: &InMemoryGuardStore,
        node: &NodeIdentity,
        generation: u64,
        event: NodeEvent,
    ) {
        if event.payload.len() > 1024
            || !matches!(
                event.topic.as_str(),
                "webrtc.connected"
                    | "webrtc.degraded"
                    | "webrtc.recovering"
                    | "webrtc.quality"
                    | "webrtc.failed"
                    | "webrtc.closed"
            )
            || !store
                .get_node(&node.node_id)
                .is_some_and(|n| n.identity == *node && n.generation == generation)
        {
            return;
        }
        let Ok(body) = RtcTransportEvent::decode(event.payload.as_slice()) else {
            return;
        };
        let Some(output) = &body.output else { return };
        let Ok(now) = http_now_ms() else { return };
        if event.event_id != format!("rtc-{}-{}", output.output_id, output.event_sequence)
            || output.observed_at_ms.abs_diff(now) > 30000
            || body.loss_per_mille.is_some_and(|v| v > 1000)
        {
            return;
        }
        let Ok(Some((_, route))) = store.resolve_active_allocation(&body.stream_id) else {
            return;
        };
        if route.instance_id != node.instance_id || route.node_id != node.node_id {
            return;
        }
        let mut samples = self.samples.lock();
        let Some(s) = samples.get_mut(&output.output_id) else {
            return;
        };
        if s.stream != body.stream_id
            || s.route != route.route_id
            || s.instance != node.instance_id
            || s.peer != body.peer_id
            || s.subscription != body.subscription_id
            || s.input != output.input_generation
            || output.negotiation < s.generation
            || output.negotiation > s.generation.saturating_add(1)
            || s.until <= now
        {
            return;
        }
        s.transport.observe(&event.topic, output, &body);
    }

    pub(crate) fn reconcile(&self, store: InMemoryGuardStore, node: NodeIdentity, generation: u64) {
        let Some(cfg) = self.streams.get(&node.node_id).cloned() else {
            return;
        };
        let Ok(now) = http_now_ms() else { return };
        let streams: std::collections::BTreeSet<_> = self
            .samples
            .lock()
            .values()
            .filter(|s| s.instance == node.instance_id && s.until > now && !s.transport.closed)
            .map(|s| s.stream.clone())
            .collect();
        if streams.is_empty() {
            return;
        }
        let mut active = self.reconciling.lock();
        if active.get(&node.node_id).is_some_and(|v| *v >= generation) {
            return;
        }
        active.insert(node.node_id.clone(), generation);
        drop(active);
        let dispatch = self.clone();
        base::tokio::spawn(async move {
            let work = async {
                for stream in streams {
                    let Ok(Some((lease, route))) = store.resolve_active_allocation(&stream) else {
                        continue;
                    };
                    if route.node_id != node.node_id || route.instance_id != node.instance_id {
                        continue;
                    }
                    let Some(snapshot) = read_snapshot(&cfg, &node.instance_id, &stream).await
                    else {
                        continue;
                    };
                    let Ok(Some((current, active))) = store.resolve_active_allocation(&stream)
                    else {
                        continue;
                    };
                    if current.lease_id != lease.lease_id
                        || route.route_id != active.route_id
                        || active.node_id != node.node_id
                        || active.instance_id != node.instance_id
                        || !store.get_node(&node.node_id).is_some_and(|n| {
                            n.identity == node
                                && n.generation == generation
                                && n.connection == ConnectionState::Connected
                        })
                    {
                        continue;
                    }
                    let Ok(now) = http_now_ms() else { break };
                    let mut samples = dispatch.samples.lock();
                    for output in snapshot.outputs {
                        if let Some(s) = samples.get_mut(&output.output_id)
                            && s.stream == stream
                            && s.route == route.route_id
                            && s.instance == node.instance_id
                            && s.input == output.input_generation
                            && output.negotiation >= s.generation
                            && output.observed_at_ms.abs_diff(now) <= 3000
                            && output.expires_at_ms > now
                        {
                            s.transport.reconcile(&output);
                        }
                    }
                }
            };
            let _ = base::tokio::time::timeout(Duration::from_secs(5), work).await;
            let mut active = dispatch.reconciling.lock();
            if active.get(&node.node_id) == Some(&generation) {
                active.remove(&node.node_id);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(negotiation: u64, event_sequence: u64) -> RtcOutputSnapshot {
        RtcOutputSnapshot {
            negotiation,
            event_sequence,
            observed_at_ms: 1234,
            ..Default::default()
        }
    }

    #[test]
    fn duplicate_old_generation_and_late_events_do_not_reopen_output() {
        let mut t = Timeline::default();
        let event = RtcTransportEvent::default();
        t.observe("webrtc.connected", &output(1, 1), &event);
        t.observe("webrtc.closed", &output(1, 1), &event);
        t.observe("webrtc.recovering", &output(2, 2), &event);
        t.observe("webrtc.closed", &output(1, 3), &event);
        t.observe("webrtc.degraded", &output(2, 1), &event);
        assert_eq!(t.events.len(), 2);
        assert!(!t.closed && !t.gap);
        t.observe("webrtc.failed", &output(2, 3), &event);
        t.observe("webrtc.closed", &output(2, 4), &event);
        t.observe("webrtc.connected", &output(3, 5), &event);
        t.reconcile(&output(3, 6));
        assert!(t.closed && t.reconciled_at.is_none());
        assert_eq!(t.events.len(), 4);
        assert_eq!(t.events[2]["topic"], "webrtc.failed");
        assert_eq!(t.events[3]["topic"], "webrtc.closed");
    }

    #[test]
    fn reconnect_records_watermark_without_inventing_history() {
        let mut t = Timeline::default();
        let event = RtcTransportEvent::default();
        t.observe("webrtc.connected", &output(1, 1), &event);
        t.reconcile(&output(2, 5));
        t.reconcile(&output(1, 6));
        t.observe("webrtc.degraded", &output(2, 4), &event);
        assert!(t.gap);
        assert_eq!(t.reconciled_at, Some(1234));
        assert_eq!(t.seq, 5);
        assert_eq!(t.events.len(), 1);
        t.observe("webrtc.quality", &output(2, 6), &event);
        assert_eq!(t.events.len(), 2);
    }

    #[test]
    fn missing_or_evicted_events_mark_history_gap() {
        let event = RtcTransportEvent::default();
        let mut t = Timeline::default();
        t.observe("webrtc.quality", &output(1, 2), &event);
        assert!(t.gap);
        let mut t = Timeline::default();
        for seq in 1..=33 {
            t.observe("webrtc.quality", &output(1, seq), &event);
        }
        assert!(t.gap);
        assert_eq!(t.events.len(), 32);
        assert_eq!(t.events[0]["sequence"], 2);
    }
}
