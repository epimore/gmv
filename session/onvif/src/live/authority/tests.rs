use super::*;
use tonic::Code;

#[test]
fn digest_is_bound_to_phase_target_nonce_and_request_identity() {
    let target = "rtsp://192.0.2.10/example";
    let track = "rtsp://192.0.2.10/example/track";
    let mut grant = Grant::new(Url::parse(target).unwrap());
    let credential = credentials::Credential {
        authentication: credentials::AuthMode::Digest,
        device_ips: Vec::new(),
        username: "fixture".to_owned().into(),
        password: "fixture-only".to_owned().into(),
    };
    let request = |id, method: RtspMethod, uri: &str, nonce: &str| DigestRequest {
        request_id: id,
        method: method as i32,
        target: uri.to_owned(),
        challenge: Some(DigestChallenge {
            algorithm: DigestAlgorithm::Sha256 as i32,
            realm: "fixture".to_owned(),
            nonce: nonce.to_owned(),
            ..DigestChallenge::default()
        }),
        ..DigestRequest::default()
    };

    let mut sign = |req: DigestRequest| {
        let method = RtspMethod::try_from(req.method).unwrap();
        grant
            .sign(req, method, &credential, false)
            .map(|result| result.into_inner().authorization)
            .map_err(|error| error.code())
    };
    assert_eq!(
        sign(request(1, RtspMethod::Setup, track, "first")),
        Err(Code::PermissionDenied)
    );
    assert_eq!(
        sign(request(1, RtspMethod::Unspecified, target, "first")),
        Err(Code::PermissionDenied)
    );
    let describe = request(1, RtspMethod::Describe, target, "first");
    let initial = sign(describe.clone()).unwrap();
    assert!(initial.contains("nc=00000001"));
    assert!(sign(describe.clone()).is_ok_and(|value| value == initial));
    assert_eq!(
        sign(request(1, RtspMethod::Describe, target, "other")),
        Err(Code::AlreadyExists)
    );

    grant.connection.track = Some(Url::parse(track).unwrap());
    let audio = "rtsp://192.0.2.10/example/listen";
    grant.connection.listen = Some(Url::parse(audio).unwrap());
    let mut sign = |req: DigestRequest| {
        let method = RtspMethod::try_from(req.method).unwrap();
        grant
            .sign(req, method, &credential, false)
            .map(|result| result.into_inner().authorization)
            .map_err(|error| error.code())
    };
    assert_eq!(
        sign(request(2, RtspMethod::Setup, target, "first")),
        Err(Code::PermissionDenied)
    );
    assert_eq!(
        sign(request(
            2,
            RtspMethod::Setup,
            "rtsp://192.0.2.10/other/track",
            "first"
        )),
        Err(Code::PermissionDenied)
    );
    assert!(
        sign(request(2, RtspMethod::Setup, track, "first"))
            .is_ok_and(|value| value.contains("nc=00000002"))
    );
    assert_eq!(
        sign(request(3, RtspMethod::Play, audio, "first")),
        Err(Code::PermissionDenied)
    );
    assert!(sign(request(3, RtspMethod::Setup, audio, "first")).is_ok());
    let mut fresh = request(4, RtspMethod::Play, target, "second");
    fresh.challenge.as_mut().unwrap().stale = true;
    assert!(sign(fresh).is_ok_and(|value| value.contains("nc=00000001")));
    assert_eq!(sign(describe), Err(Code::AlreadyExists));
    assert_eq!(
        sign(request(5, RtspMethod::Play, target, "first")),
        Err(Code::PermissionDenied)
    );
    assert!(
        sign(request(6, RtspMethod::Teardown, target, "second"))
            .is_ok_and(|value| value.contains("nc=00000002"))
    );
}
