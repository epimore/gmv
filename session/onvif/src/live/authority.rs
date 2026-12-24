use std::{collections::VecDeque, time::Duration};

use digest_auth::{
    Algorithm, AlgorithmType, AuthContext, Charset, HttpMethod, Qop, WwwAuthenticateHeader,
};
use gmv_protocol::session::onvif::v1::{
    BindListenTrackRequest, BindVideoTrackRequest, DigestAlgorithm, DigestChallenge, DigestRequest,
    DigestResponse, PullAuthorization, PullConnection, PullTarget, RtspMethod,
    pull_authority_server::PullAuthority,
};
use sha2::{Digest as _, Sha256};
use tonic::{Request, Response, Status};
use url::Url;

#[cfg(test)]
mod tests;

use super::{Input, Live, PullRoute, credentials, device, now_ms};

pub(super) struct Grant {
    target: Url,
    generation: u64,
    revoking: bool,
    connection: Connection,
}
#[derive(Default)]
pub(super) struct Connection {
    track: Option<Url>,
    listen: Option<Url>,
    prompt: Option<WwwAuthenticateHeader>,
    seen_nonces: Vec<String>,
    highest_request: u64,
    responses: VecDeque<(DigestRequest, String)>,
}

impl Grant {
    pub(super) fn new(target: Url) -> Self {
        Self {
            target,
            generation: 0,
            revoking: false,
            connection: Connection::default(),
        }
    }

    pub(super) fn revoke(&mut self) {
        self.revoking = true;
        self.connection.responses.clear();
    }

    fn assert_generation(&self, generation: u64) -> Result<(), Status> {
        if generation == 0 || generation != self.generation {
            return Err(Status::permission_denied(
                "pull connection generation is not current",
            ));
        }
        Ok(())
    }
}

impl Live {
    async fn authorize_peer<T>(
        &self,
        request: &Request<T>,
        connection: Option<&PullConnection>,
        closing: bool,
    ) -> Result<Input, Status> {
        let deny = || Status::permission_denied("pull grant is unavailable");
        let binding = connection
            .and_then(|connection| connection.binding.as_ref())
            .ok_or_else(deny)?;
        let peer = self.0.peers.get(&binding.stream_node_id).ok_or_else(deny)?;
        let certified = request
            .peer_certs()
            .and_then(|certs| {
                certs
                    .first()
                    .map(|cert| Sha256::digest(cert.as_ref())[..] == peer.fingerprint)
            })
            .unwrap_or(false);
        if !certified
            || self.0.catalog.cancel.is_cancelled()
            || binding.session_instance_id != self.0.catalog.instance_id
        {
            return Err(deny());
        }
        let input = self.input(&binding.stream_id).await?;
        if input.binding.as_ref() != Some(binding)
            || !(matches!(input.state, 1 | 2) || closing && input.state == 5)
        {
            return Err(deny());
        }
        if !closing && binding.deadline_epoch_ms.min(input.shared_expires) <= now_ms() {
            return Err(Status::failed_precondition(
                "ONVIF pull authorization expired",
            ));
        }
        if !closing {
            self.profile(&input.source).await?;
        }
        Ok(input)
    }
}

#[tonic::async_trait]
impl PullAuthority for Live {
    async fn acquire_target(
        &self,
        request: Request<PullConnection>,
    ) -> Result<Response<PullTarget>, Status> {
        let input = self
            .authorize_peer(&request, Some(request.get_ref()), false)
            .await?;
        let connection = request.get_ref();
        let binding = connection
            .binding
            .as_ref()
            .ok_or_else(|| Status::permission_denied("missing pull binding"))?;
        let generation = connection.connection_generation;
        match self.pull_route(binding).await? {
            PullRoute::Active => {}
            PullRoute::Pending => {
                return Err(Status::unavailable(
                    "pull route is awaiting Guard reconciliation",
                ));
            }
            PullRoute::Revoked => return Err(Status::permission_denied("pull route was revoked")),
            PullRoute::Stale => {
                return Err(Status::permission_denied(
                    "pull route instance or resource changed",
                ));
            }
        }
        self.authorize_peer(&request, Some(connection), false)
            .await?;
        let mut grants = self.0.contexts.lock().await;
        let grant = grants
            .get_mut(&input.id)
            .ok_or_else(|| Status::permission_denied("pull grant requires a new generation"))?;
        if grant.revoking {
            return Err(Status::permission_denied("pull grant is being revoked"));
        }
        if generation != 0 && generation == grant.generation.saturating_add(1) {
            grant.generation = generation;
            grant.connection = Connection::default();
        }
        grant.assert_generation(generation)?;
        Ok(Response::new(PullTarget {
            uri: grant.target.to_string(),
        }))
    }

    async fn validate_pull(
        &self,
        request: Request<PullConnection>,
    ) -> Result<Response<PullAuthorization>, Status> {
        let connection = request.get_ref();
        self.authorize_peer(&request, Some(connection), false)
            .await?;
        let binding = connection.binding.as_ref().expect("validated pull binding");
        // Guard may be absent or rebuilding its projection. Only a known invalid route
        // can revoke the existing Session grant before its local expiry.
        match base::tokio::time::timeout(Duration::from_millis(750), self.pull_route(binding)).await
        {
            Ok(Ok(PullRoute::Revoked)) => {
                return Err(Status::permission_denied("pull route was revoked"));
            }
            Ok(Ok(PullRoute::Stale)) => {
                return Err(Status::permission_denied(
                    "pull route instance or resource changed",
                ));
            }
            Ok(Err(error))
                if !matches!(
                    error.code(),
                    tonic::Code::Unavailable | tonic::Code::DeadlineExceeded
                ) =>
            {
                return Err(error);
            }
            _ => {}
        }

        let input = self
            .authorize_peer(&request, Some(connection), false)
            .await?;
        let grants = self.0.contexts.lock().await;
        let grant = grants
            .get(&input.id)
            .ok_or_else(|| Status::permission_denied("pull grant is no longer available"))?;
        grant.assert_generation(connection.connection_generation)?;
        if grant.revoking || grant.connection.track.is_none() {
            return Err(Status::permission_denied(
                "pull connection is not authorized",
            ));
        }
        Ok(Response::new(PullAuthorization {
            expires_at_epoch_ms: binding.deadline_epoch_ms.min(input.shared_expires),
        }))
    }

    async fn bind_video_track(
        &self,
        request: Request<BindVideoTrackRequest>,
    ) -> Result<Response<PullTarget>, Status> {
        let input = self
            .authorize_peer(&request, request.get_ref().connection.as_ref(), false)
            .await?;
        let req = request.into_inner();
        let mut grants = self.0.contexts.lock().await;
        let grant = grants
            .get_mut(&input.id)
            .ok_or_else(|| Status::permission_denied("pull grant is no longer available"))?;
        grant.assert_generation(
            req.connection
                .ok_or_else(|| Status::invalid_argument("pull connection is required"))?
                .connection_generation,
        )?;
        if grant.revoking {
            return Err(Status::permission_denied("pull grant is being revoked"));
        }
        if !req.aggregate_control.is_empty()
            && req.aggregate_control != "*"
            && req.aggregate_control != grant.target.as_str()
        {
            return Err(Status::permission_denied(
                "SDP aggregate control changes the approved URI",
            ));
        }
        let track = device::track_target(&grant.target, &req.content_base, &req.video_control)?;
        if grant
            .connection
            .track
            .as_ref()
            .is_some_and(|current| *current != track)
        {
            return Err(Status::already_exists("SDP video track is already bound"));
        }
        let uri = track.to_string();
        grant.connection.track = Some(track);
        Ok(Response::new(PullTarget { uri }))
    }

    async fn bind_listen_track(
        &self,
        request: Request<BindListenTrackRequest>,
    ) -> Result<Response<PullTarget>, Status> {
        let input = self
            .authorize_peer(&request, request.get_ref().connection.as_ref(), false)
            .await?;
        let req = request.into_inner();
        let mut grants = self.0.contexts.lock().await;
        let grant = grants
            .get_mut(&input.id)
            .ok_or_else(|| Status::permission_denied("pull grant is unavailable"))?;
        grant.assert_generation(
            req.connection
                .ok_or_else(|| Status::invalid_argument("missing connection"))?
                .connection_generation,
        )?;
        let track = device::track_target(&grant.target, &req.content_base, &req.audio_control)?;
        if grant.revoking
            || grant
                .connection
                .track
                .as_ref()
                .is_none_or(|video| video == &track)
            || grant
                .connection
                .listen
                .as_ref()
                .is_some_and(|old| old != &track)
        {
            return Err(Status::permission_denied("listen track binding rejected"));
        }
        let uri = track.to_string();
        grant.connection.listen = Some(track);
        Ok(Response::new(PullTarget { uri }))
    }

    async fn authorize_request(
        &self,
        request: Request<DigestRequest>,
    ) -> Result<Response<DigestResponse>, Status> {
        let method = RtspMethod::try_from(request.get_ref().method)
            .map_err(|_| Status::invalid_argument("unknown RTSP method"))?;
        let input = self
            .authorize_peer(
                &request,
                request.get_ref().connection.as_ref(),
                method == RtspMethod::Teardown,
            )
            .await?;
        let credential_ref = self
            .0
            .catalog
            .catalog
            .get(&input.source.device_id)
            .await?
            .credential_ref;
        let credential =
            credentials::open(&self.0.catalog.credentials_dir, &credential_ref).await?;
        let current = self
            .authorize_peer(
                &request,
                request.get_ref().connection.as_ref(),
                method == RtspMethod::Teardown,
            )
            .await?;
        let req = request.into_inner();
        let generation = req
            .connection
            .as_ref()
            .ok_or_else(|| Status::invalid_argument("pull connection is required"))?
            .connection_generation;
        let mut grants = self.0.contexts.lock().await;
        let grant = grants
            .get_mut(&current.id)
            .ok_or_else(|| Status::permission_denied("pull grant is no longer available"))?;
        grant.assert_generation(generation)?;
        if grant.revoking && method != RtspMethod::Teardown {
            return Err(Status::permission_denied("pull grant is being revoked"));
        }
        grant.sign(req, method, &credential, self.0.allow_legacy_md5)
    }
}

impl Grant {
    fn sign(
        &mut self,
        req: DigestRequest,
        method: RtspMethod,
        credential: &credentials::Credential,
        allow_legacy_md5: bool,
    ) -> Result<Response<DigestResponse>, Status> {
        let state = &mut self.connection;
        let mut setup = state.track.iter().chain(&state.listen);
        let (method_name, permitted_target) = match method {
            RtspMethod::Describe => ("DESCRIBE", Some(&self.target)),
            RtspMethod::Setup => ("SETUP", setup.find(|uri| uri.as_str() == req.target)),
            RtspMethod::Play if state.track.is_some() => ("PLAY", Some(&self.target)),
            RtspMethod::GetParameter if state.track.is_some() => {
                ("GET_PARAMETER", Some(&self.target))
            }
            RtspMethod::Options if state.track.is_some() => ("OPTIONS", Some(&self.target)),
            RtspMethod::Teardown if state.track.is_some() => ("TEARDOWN", Some(&self.target)),
            _ => {
                return Err(Status::permission_denied(
                    "RTSP method is not authorized for this phase",
                ));
            }
        };
        if permitted_target.is_none_or(|uri| uri.as_str() != req.target) || req.request_id == 0 {
            return Err(Status::permission_denied(
                "RTSP request target is outside the approved profile",
            ));
        }
        if req.request_id <= state.highest_request {
            let auth = state
                .responses
                .iter()
                .find(|(previous, _)| previous.request_id == req.request_id)
                .filter(|(previous, _)| {
                    *previous == req
                        && req.challenge.as_ref().is_some_and(|challenge| {
                            state
                                .prompt
                                .as_ref()
                                .is_some_and(|prompt| prompt.nonce == challenge.nonce)
                        })
                })
                .map(|(_, response)| response.clone())
                .ok_or_else(|| {
                    Status::already_exists("Digest request identity is no longer reusable")
                })?;
            return Ok(Response::new(DigestResponse {
                authorization: auth,
            }));
        }
        let challenge = req
            .challenge
            .as_ref()
            .ok_or_else(|| Status::invalid_argument("Digest challenge is required"))?;
        let prompt = make_prompt(challenge, allow_legacy_md5)?;
        if let Some(current) = state.prompt.as_ref()
            && (current.realm != prompt.realm || current.algorithm != prompt.algorithm)
        {
            return Err(Status::permission_denied("Digest protection space changed"));
        }
        let refresh = state
            .prompt
            .as_ref()
            .is_none_or(|current| current.nonce != prompt.nonce);
        if refresh {
            if state.seen_nonces.contains(&prompt.nonce) {
                return Err(Status::permission_denied(
                    "Digest nonce was already replaced",
                ));
            }
            if state.seen_nonces.len() >= 32 {
                return Err(Status::resource_exhausted(
                    "Digest challenge update budget exhausted",
                ));
            }
            state.seen_nonces.push(prompt.nonce.clone());
            state.prompt = Some(prompt);
        }
        let prompt = state
            .prompt
            .as_mut()
            .ok_or_else(|| Status::internal("Digest state unavailable"))?;
        if prompt.opaque != challenge.opaque || prompt.nc >= 32_768 {
            return Err(Status::failed_precondition(
                "Digest context must be renewed",
            ));
        }
        let context = AuthContext::new_with_method(
            credential.username.as_str(),
            credential.password.as_str(),
            req.target.as_str(),
            None::<&[u8]>,
            HttpMethod::from(method_name),
        );
        let authorization = prompt
            .respond(&context)
            .map_err(|_| Status::failed_precondition("Digest response could not be created"))?
            .to_string();
        state.highest_request = req.request_id;
        state.responses.push_back((req, authorization.clone()));
        if state.responses.len() > 16 {
            state.responses.pop_front();
        }
        Ok(Response::new(DigestResponse { authorization }))
    }
}

fn make_prompt(
    challenge: &DigestChallenge,
    allow_md5: bool,
) -> Result<WwwAuthenticateHeader, Status> {
    let valid = |s: &str| {
        !s.is_empty()
            && s.len() <= 256
            && s.bytes().all(|byte| {
                byte.is_ascii_graphic() && !matches!(byte, b'"' | b'\\') || byte == b' '
            })
    };
    if !valid(&challenge.realm)
        || !valid(&challenge.nonce)
        || challenge
            .opaque
            .as_deref()
            .is_some_and(|value| !valid(value))
    {
        return Err(Status::invalid_argument("invalid Digest challenge fields"));
    }
    let algorithm = match DigestAlgorithm::try_from(challenge.algorithm) {
        Ok(DigestAlgorithm::Sha256) => AlgorithmType::SHA2_256,
        Ok(DigestAlgorithm::Md5) if allow_md5 => AlgorithmType::MD5,
        _ => return Err(Status::unimplemented("unsupported RTSP Digest algorithm")),
    };
    Ok(WwwAuthenticateHeader {
        domain: None,
        realm: challenge.realm.clone(),
        nonce: challenge.nonce.clone(),
        opaque: challenge.opaque.clone(),
        stale: challenge.stale,
        algorithm: Algorithm::new(algorithm, false),
        qop: Some(vec![Qop::AUTH]),
        userhash: false,
        charset: Charset::ASCII,
        nc: 0,
    })
}
