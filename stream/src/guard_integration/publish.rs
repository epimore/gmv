use super::{NodeIdentity, NodeKind, StreamControlRpc, now_ms};
use gmv_protocol::stream::v1::{
    PublishBinding, PublishKey, PublishSnapshot, PublishState,
    publish_control_server::PublishControl,
};
use std::collections::HashMap;
use tonic::{Request, Response, Status};

pub(crate) struct PublishRpc {
    pub guard: String,
    pub control: StreamControlRpc,
}

#[derive(Clone, Default)]
pub(super) struct Reservations(HashMap<String, (PublishBinding, PublishState)>);

fn invalid() -> Status {
    Status::invalid_argument("invalid_publish_binding")
}

fn logical(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
}

fn check_key(key: &PublishKey, receiver: &NodeIdentity) -> Result<(), Status> {
    if key.receiver.as_ref() != Some(receiver) || receiver.kind != NodeKind::Stream as i32 {
        return Err(Status::permission_denied("publish_receiver_mismatch"));
    }
    if !logical(&key.target_id)
        || !uuid::Uuid::parse_str(&key.publish_id)
            .is_ok_and(|id| !id.is_nil() && id.to_string() == key.publish_id)
        || key.owner_digest.len() != 64
        || !key.owner_digest.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(invalid());
    }
    Ok(())
}

impl Reservations {
    fn expire(&mut self, now: i64) {
        self.0.retain(|_, (binding, state)| {
            if *state == PublishState::Reserved && now >= binding.expires_at_ms {
                *state = PublishState::Expired;
            }
            now < binding.expires_at_ms.saturating_add(90_000)
        });
    }

    pub(super) fn active(&mut self, now: i64) -> bool {
        self.expire(now);
        self.0
            .values()
            .any(|(_, state)| *state == PublishState::Reserved)
    }

    pub(super) fn drain(&mut self, now: i64) {
        self.expire(now);
        for (_, state) in self.0.values_mut() {
            if *state == PublishState::Reserved {
                *state = PublishState::Closed;
            }
        }
    }

    fn query(
        &mut self,
        key: &PublishKey,
        receiver: &NodeIdentity,
        now: i64,
    ) -> Result<PublishSnapshot, Status> {
        check_key(key, receiver)?;
        self.expire(now);
        let (binding, state) = self
            .0
            .get(&key.publish_id)
            .filter(|(binding, _)| binding.key.as_ref() == Some(key))
            .ok_or_else(|| Status::not_found("publish_unknown"))?;
        Ok(PublishSnapshot {
            binding: Some(binding.clone()),
            state: *state as i32,
            observed_at_ms: now,
        })
    }

    fn apply(
        &mut self,
        binding: PublishBinding,
        receiver: &NodeIdentity,
        close: bool,
        now: i64,
    ) -> Result<PublishSnapshot, Status> {
        let key = binding.key.as_ref().ok_or_else(invalid)?;
        check_key(key, receiver)?;
        let publisher = binding.publisher.as_ref().ok_or_else(invalid)?;
        if publisher.kind != NodeKind::Stream as i32
            || !logical(&publisher.node_id)
            || !logical(&publisher.instance_id)
            || publisher == receiver
            || !logical(&binding.source_id)
            || !logical(&binding.media_profile)
            || binding.source_generation == 0
            || binding.expires_at_ms > now.saturating_add(30_000)
        {
            return Err(invalid());
        }
        self.expire(now);
        let state = if let Some((existing, state)) = self.0.get_mut(&key.publish_id) {
            if existing != &binding {
                return Err(Status::already_exists("publish_binding_conflict"));
            }
            if close && *state == PublishState::Reserved {
                *state = PublishState::Closed;
            }
            *state
        } else {
            if binding.expires_at_ms <= now {
                return Err(Status::deadline_exceeded("publish_lease_expired"));
            }
            if self.0.len() >= 2048 {
                return Err(Status::resource_exhausted("publish_record_limit"));
            }
            if !close {
                let mut active = self
                    .0
                    .values()
                    .filter(|(_, state)| *state == PublishState::Reserved);
                if active.clone().count() >= 64 {
                    return Err(Status::resource_exhausted("publish_capacity"));
                }
                if active.any(|(other, _)| {
                    other
                        .key
                        .as_ref()
                        .is_some_and(|k| k.target_id == key.target_id)
                }) {
                    return Err(Status::already_exists("publish_target_busy"));
                }
            }
            // Keep an early cancellation until after its lease so late reserve cannot reopen it.
            let state = if close {
                PublishState::Closed
            } else {
                PublishState::Reserved
            };
            self.0
                .insert(key.publish_id.clone(), (binding.clone(), state));
            state
        };
        Ok(PublishSnapshot {
            binding: Some(binding),
            state: state as i32,
            observed_at_ms: now,
        })
    }
}

#[tonic::async_trait]
impl PublishControl for PublishRpc {
    async fn reserve_publish(
        &self,
        request: Request<PublishBinding>,
    ) -> Result<Response<PublishSnapshot>, Status> {
        crate::rtc::authenticate(&self.guard, &request)?;
        let _permit = self
            .control
            .admission
            .acquire()
            .ok_or_else(|| Status::unavailable("component_draining"))?;
        let mut control = self.control.inner.lock().await;
        let receiver = control.identity.clone();
        control
            .publications
            .apply(request.into_inner(), &receiver, false, now_ms())
            .map(Response::new)
    }

    async fn query_publish(
        &self,
        request: Request<PublishKey>,
    ) -> Result<Response<PublishSnapshot>, Status> {
        crate::rtc::authenticate(&self.guard, &request)?;
        let mut control = self.control.inner.lock().await;
        let receiver = control.identity.clone();
        control
            .publications
            .query(request.get_ref(), &receiver, now_ms())
            .map(Response::new)
    }

    async fn close_publish(
        &self,
        request: Request<PublishBinding>,
    ) -> Result<Response<PublishSnapshot>, Status> {
        crate::rtc::authenticate(&self.guard, &request)?;
        let mut control = self.control.inner.lock().await;
        let receiver = control.identity.clone();
        control
            .publications
            .apply(request.into_inner(), &receiver, true, now_ms())
            .map(Response::new)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (NodeIdentity, PublishBinding) {
        let receiver = NodeIdentity {
            node_id: "public".into(),
            instance_id: "instance".into(),
            kind: NodeKind::Stream as i32,
        };
        let binding = PublishBinding {
            key: Some(PublishKey {
                publish_id: uuid::Uuid::now_v7().to_string(),
                target_id: "target".into(),
                receiver: Some(receiver.clone()),
                owner_digest: "a".repeat(64),
            }),
            publisher: Some(NodeIdentity {
                node_id: "edge".into(),
                instance_id: "sender".into(),
                kind: NodeKind::Stream as i32,
            }),
            source_id: "device-1".into(),
            media_profile: "main".into(),
            source_generation: 4,
            expires_at_ms: 1000,
        };
        (receiver, binding)
    }

    #[test]
    fn publish_replay_is_fenced_by_instance_owner_and_generation() {
        let (mut node, b) = fixture();
        let mut r = Reservations::default();
        for now in [10, 15] {
            assert_eq!(
                r.apply(b.clone(), &node, false, now).unwrap().state(),
                PublishState::Reserved
            );
        }
        let mut drift = b.clone();
        drift.source_generation += 1;
        assert!(r.apply(drift.clone(), &node, false, 20).is_err());
        assert!(r.apply(drift, &node, true, 20).is_err());
        let mut wrong = b.key.clone().unwrap();
        wrong.owner_digest = "b".repeat(64);
        assert!(r.query(&wrong, &node, 30).is_err());
        let mut other = fixture().1;
        assert!(r.apply(other.clone(), &node, false, 31).is_err());
        for close in [true, true, false] {
            assert_eq!(
                r.apply(b.clone(), &node, close, 35).unwrap().state(),
                PublishState::Closed
            );
        }
        other.source_generation += 1;
        r.apply(other.clone(), &node, false, 36).unwrap();
        r.apply(b.clone(), &node, true, 37).unwrap();
        assert_eq!(
            r.query(other.key.as_ref().unwrap(), &node, 38)
                .unwrap()
                .state(),
            PublishState::Reserved
        );
        node.instance_id = "restart".into();
        assert!(r.apply(b.clone(), &node, true, 39).is_err());
        assert!(Reservations::default().apply(b, &node, false, 39).is_err());
    }

    #[test]
    fn publish_cancel_first_expiry_and_drain_are_terminal() {
        let (node, b) = fixture();
        let mut r = Reservations::default();
        r.apply(b.clone(), &node, true, 1).unwrap();
        assert_eq!(
            r.apply(b, &node, false, 2).unwrap().state(),
            PublishState::Closed
        );
        let (_, b) = fixture();
        r.apply(b.clone(), &node, false, 3).unwrap();
        assert!(r.active(999));
        assert!(!r.active(1000));
        assert_eq!(
            r.apply(b.clone(), &node, true, 1000).unwrap().state(),
            PublishState::Expired
        );
        assert_eq!(
            r.apply(b.clone(), &node, false, 999).unwrap().state(),
            PublishState::Expired
        );
        assert!(r.query(b.key.as_ref().unwrap(), &node, 91000).is_err());
        assert!(r.apply(b, &node, false, 91001).is_err());
        assert!(r.0.is_empty());
        let (_, b) = fixture();
        r.apply(b.clone(), &node, false, 3).unwrap();
        r.drain(5);
        assert!(!r.active(6));
        assert_eq!(
            r.apply(b, &node, false, 7).unwrap().state(),
            PublishState::Closed
        );
    }

    #[test]
    fn publish_rejects_unknown_authority_and_invalid_lease() {
        let (node, b) = fixture();
        let mut r = Reservations::default();
        for kind in [0, 1, 999] {
            let mut wrong = b.clone();
            wrong.publisher.as_mut().unwrap().kind = kind;
            assert!(r.apply(wrong, &node, false, 5).is_err());
        }
        for expiry in [0, 5, 30006] {
            let mut wrong = b.clone();
            wrong.expires_at_ms = expiry;
            assert!(r.apply(wrong, &node, false, 5).is_err());
        }
        assert!(r.0.is_empty());
    }
}
