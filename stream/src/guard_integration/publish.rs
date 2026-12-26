use super::{NodeIdentity, NodeKind, StreamControlRpc, now_ms};
use crate::rtc::{
    authenticate,
    uplink::{Link, Remote},
};
use base::utils::rt::GlobalRuntime;
use gmv_protocol::stream::v1::{
    PublishAnswer, PublishBinding, PublishCheck, PublishKey, PublishOffer, PublishOutputAction,
    PublishOutputRequest, PublishPermit, PublishRenewal, PublishSnapshot, PublishState,
    publish_control_server::PublishControl, publish_ingress_server::PublishIngress,
};
use std::{collections::HashMap, net::Ipv4Addr};
use tonic::{Request, Response, Status};

#[derive(Clone)]
pub(crate) struct PublishRpc {
    pub guard: String,
    pub control: StreamControlRpc,
    pub runtime: GlobalRuntime,
    pub media_ip: Ipv4Addr,
    pub remotes: HashMap<String, Remote>,
    pub publishers: HashMap<String, String>,
}
#[derive(Clone, Default)]
pub(super) struct Reservations(
    HashMap<String, (PublishBinding, PublishState)>,
    HashMap<String, Link>,
);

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
        self.1.retain(|_, link| {
            if now >= link.until() {
                link.stop("expired");
            }
            if link
                .answer
                .as_ref()
                .is_some_and(|(_, _, at)| at.elapsed().as_secs() >= 20 || !link.running())
            {
                link.answer = None;
            }
            now < link.until().saturating_add(90_000)
        });
        self.0.retain(|id, (binding, state)| {
            let deadline = self.1.get(id).map_or(binding.expires_at_ms, Link::until);
            if *state == PublishState::Reserved && now >= deadline {
                *state = PublishState::Expired;
            }
            now < deadline.saturating_add(90_000)
        });
    }

    pub(super) fn active(&mut self, now: i64) -> bool {
        self.expire(now);
        self.1.values().any(Link::running)
            || self
                .0
                .values()
                .any(|(_, state)| *state == PublishState::Reserved)
    }

    pub(super) fn drain(&mut self, now: i64) {
        self.expire(now);
        for link in self.1.values() {
            link.stop("draining");
        }
        for (_, state) in self.0.values_mut() {
            if *state == PublishState::Reserved {
                *state = PublishState::Closed;
            }
        }
    }

    pub(crate) fn viewer(&mut self, id: &str, now: i64) -> Option<Link> {
        self.expire(now);
        let (binding, state) = self.0.get(id)?;
        let link = self.1.get(id)?;
        (*state == PublishState::Reserved && &link.binding == binding && link.ready(now))
            .then(|| link.clone())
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
            media: self.1.get(&key.publish_id).map(Link::snapshot),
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
            if self.1.contains_key(&key.publish_id) || self.0.len() >= 2048 {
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
        let link = self.1.get(&key.publish_id);
        if close && let Some(link) = link {
            link.stop("revoked");
        }
        Ok(PublishSnapshot {
            media: link.map(Link::snapshot),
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
        let key = request.get_ref().key.clone().ok_or_else(invalid)?;
        let result = control
            .publications
            .apply(request.into_inner(), &receiver, true, now_ms())?;
        let link = control.publications.1.get(&key.publish_id).cloned();
        drop(control);
        if let Some(link) = link {
            link.wait_closed().await?;
        }
        Ok(Response::new(result))
    }
    async fn renew_publish(
        &self,
        request: Request<PublishRenewal>,
    ) -> Result<Response<PublishSnapshot>, Status> {
        authenticate(&self.guard, &request)?;
        let _permit = self
            .control
            .admission
            .acquire()
            .ok_or_else(|| Status::unavailable("component_draining"))?;
        let r = request.into_inner();
        let binding = r.binding.ok_or_else(invalid)?;
        let key = binding.key.as_ref().ok_or_else(invalid)?;
        let mut c = self.control.inner.lock().await;
        let node = c.identity.clone();
        let registry = &mut c.publications;
        let current = registry.query(key, &node, now_ms())?;
        if current.state() != PublishState::Reserved || current.binding.as_ref() != Some(&binding) {
            return Err(invalid());
        }
        registry
            .1
            .get(&key.publish_id)
            .ok_or_else(invalid)?
            .renew(r.negotiation, r.renew_until_ms)?;
        registry.query(key, &node, now_ms()).map(Response::new)
    }
    async fn publish_output(
        &self,
        request: Request<PublishOutputRequest>,
    ) -> Result<Response<PublishSnapshot>, Status> {
        authenticate(&self.guard, &request)?;
        let r = request.into_inner();
        let action = PublishOutputAction::try_from(r.action).map_err(|_| invalid())?;
        let binding = r.binding.ok_or_else(invalid)?;
        let key = binding.key.as_ref().ok_or_else(invalid)?;
        check_key(key, key.receiver.as_ref().ok_or_else(invalid)?)?;
        let id = &key.publish_id;
        let now = now_ms();
        if r.negotiation == 0
            || action == PublishOutputAction::Unspecified
            || r.stream_id.is_empty()
            || r.subscription_id.is_empty()
            || binding.expires_at_ms > now + 30000
            || binding.source_generation == 0
        {
            return Err(invalid());
        }
        let start = action == PublishOutputAction::Start;
        let renew = action == PublishOutputAction::Renew;
        let _permit = if start || renew {
            Some(
                self.control
                    .admission
                    .acquire()
                    .ok_or_else(|| Status::unavailable("component_draining"))?,
            )
        } else {
            None
        };
        let watch = if start {
            if binding.expires_at_ms <= now || binding.expires_at_ms > r.subscription_expires_at_ms
            {
                return Err(invalid());
            }
            Some(
                self.control
                    .watch_rtc_subscription(&r.stream_id, &r.subscription_id)
                    .await
                    .ok_or_else(invalid)?,
            )
        } else {
            None
        };
        let mut c = self.control.inner.lock().await;
        if binding.publisher.as_ref() != Some(&c.identity)
            || key.receiver.as_ref() == Some(&c.identity)
        {
            return Err(invalid());
        }
        let input = Some((r.stream_id, r.subscription_id));
        let registry = &mut c.publications;
        registry.expire(now_ms());
        let links = &mut registry.1;
        let old = links.get(id);
        if old.is_some_and(|v| {
            v.binding != binding || v.input != input || r.negotiation < v.negotiation
        }) {
            return Err(invalid());
        }
        if renew {
            let link = old.ok_or_else(invalid)?;
            if r.renew_until_ms > r.subscription_expires_at_ms {
                return Err(invalid());
            }
            link.renew(r.negotiation, r.renew_until_ms)?;
        }
        if old.is_none_or(|v| v.negotiation != r.negotiation) {
            if action == PublishOutputAction::Inspect || binding.expires_at_ms <= now_ms() {
                return Err(Status::not_found("publish_output_unknown"));
            }
            if let Some(v) = old {
                if !start
                    || v.running()
                    || v.cancelled
                    || v.negotiation.checked_add(1) != Some(r.negotiation)
                {
                    return Err(invalid());
                }
            } else if links.len() >= 2048 || r.negotiation != 1 || registry.0.contains_key(id) {
                return Err(invalid());
            }
            let link = Link::new(binding.clone(), r.negotiation, input);
            if let Some(watch) = watch {
                if links.values().filter(|v| v.running()).count() >= 64
                    || links.values().any(|v| {
                        v.running()
                            && v.binding
                                .key
                                .as_ref()
                                .is_some_and(|k| k.target_id == key.target_id)
                    })
                {
                    return Err(Status::resource_exhausted("publish_target_busy"));
                }
                link.send(
                    &self.runtime,
                    self.media_ip,
                    self.remotes
                        .get(&key.target_id)
                        .ok_or_else(invalid)?
                        .clone(),
                    watch,
                )?;
            }
            links.insert(id.clone(), link);
        }
        let link = links.get_mut(id).ok_or_else(invalid)?;
        if action == PublishOutputAction::Stop {
            link.cancelled = true;
            link.stop("stopped");
        }
        let link = link.clone();
        drop(c);
        if link.until() <= now_ms() {
            link.stop("expired");
        }
        let media = link.snapshot();
        let state = if media.reason.is_empty() {
            PublishState::Reserved
        } else {
            link.wait_closed().await?;
            if media.reason == "expired" {
                PublishState::Expired
            } else {
                PublishState::Closed
            }
        };
        Ok(Response::new(PublishSnapshot {
            binding: Some(binding),
            media: Some(media),
            state: state as i32,
            observed_at_ms: now_ms(),
        }))
    }
}

#[tonic::async_trait]
impl PublishIngress for PublishRpc {
    async fn check(
        &self,
        request: Request<PublishCheck>,
    ) -> Result<Response<PublishPermit>, Status> {
        let r = request.get_ref();
        let mut b = r.binding.clone().ok_or_else(invalid)?;
        let key = b.key.as_mut().ok_or_else(invalid)?;
        authenticate(
            self.publishers.get(&key.target_id).ok_or_else(invalid)?,
            &request,
        )?;
        let c = self.control.inner.lock().await;
        let link = c.publications.1.get(&key.publish_id).ok_or_else(invalid)?;
        key.owner_digest
            .clone_from(&link.binding.key.as_ref().ok_or_else(invalid)?.owner_digest);
        if b != link.binding
            || link.input.is_some()
            || r.negotiation != link.negotiation
            || !link.running()
            || link.until() <= now_ms()
        {
            return Err(invalid());
        }
        Ok(Response::new(PublishPermit {
            negotiation: link.negotiation,
            authorized_until_ms: link.until(),
        }))
    }

    async fn accept(
        &self,
        request: Request<PublishOffer>,
    ) -> Result<Response<PublishAnswer>, Status> {
        use sha2::{Digest, Sha256};
        let r = request.get_ref();
        let binding = r.binding.as_ref().ok_or_else(invalid)?;
        let key = binding.key.as_ref().ok_or_else(invalid)?;
        authenticate(
            self.publishers.get(&key.target_id).ok_or_else(invalid)?,
            &request,
        )?;
        let _permit = self
            .control
            .admission
            .acquire()
            .ok_or_else(|| Status::unavailable("component_draining"))?;
        let mut control = self.control.inner.lock().await;
        let node = control.identity.clone();
        let registry = &mut control.publications;
        let mut authorized = binding.clone();
        let id = &key.publish_id;
        // Each deployment has its own integration identity. Only the receiver owns its reservation.
        let (actual, state) = registry.0.get(id).ok_or_else(invalid)?;
        authorized.key.as_mut().ok_or_else(invalid)?.owner_digest = actual
            .key
            .as_ref()
            .ok_or_else(invalid)?
            .owner_digest
            .clone();
        if &authorized != actual
            || *state != PublishState::Reserved
            || key.receiver.as_ref() != Some(&node)
            || binding.expires_at_ms <= now_ms()
            || r.negotiation == 0
        {
            return Err(invalid());
        }
        let old = registry.1.get(id);
        let answer = if let Some(link) = old
            && link.negotiation == r.negotiation
        {
            let (hash, answer, at) = link.answer.as_ref().ok_or_else(invalid)?;
            if !link.running()
                || at.elapsed().as_secs() >= 20
                || Sha256::digest(&r.offer)[..] != hash[..]
            {
                return Err(invalid());
            }
            answer.clone()
        } else {
            if old.is_some_and(|v| v.binding != authorized || v.negotiation >= r.negotiation) {
                return Err(invalid());
            }
            let mut link = Link::new(authorized, r.negotiation, None);
            let answer = link.receive(&self.runtime, self.media_ip, &r.offer)?;
            if let Some(v) = old {
                v.stop("superseded")
            }
            registry.1.insert(id.clone(), link);
            answer
        };
        Ok(Response::new(PublishAnswer {
            publish_id: id.clone(),
            negotiation: r.negotiation,
            answer,
        }))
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
