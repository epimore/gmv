use std::path::{Path, PathBuf};

use base::serde::Deserialize;
use base::tokio;
use base::tokio::io::AsyncReadExt as _;
use tonic::Status;
use zeroize::Zeroizing;

#[derive(Deserialize)]
#[serde(crate = "base::serde", deny_unknown_fields)]
pub(crate) struct Credential {
    pub authentication: AuthMode,
    pub device_ips: Vec<std::net::IpAddr>,
    pub username: Zeroizing<String>,
    pub password: Zeroizing<String>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(crate = "base::serde", rename_all = "snake_case")]
pub(crate) enum AuthMode {
    Digest,
    WsSecurity,
}

pub(crate) fn valid_ref(reference: &str) -> bool {
    (1..=64).contains(&reference.len())
        && reference
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

pub(crate) async fn open(directory: &Path, reference: &str) -> Result<Credential, Status> {
    if !valid_ref(reference) {
        return Err(Status::invalid_argument("invalid credential reference"));
    }
    let path = directory.join(reference);
    let permitted = tokio::fs::symlink_metadata(&path)
        .await
        .is_ok_and(|metadata| metadata.is_file());
    if !permitted {
        return Err(Status::failed_precondition("device credential unavailable"));
    }
    let mut file = tokio::fs::File::open(path)
        .await
        .map_err(|_| Status::failed_precondition("device credential unavailable"))?;
    let metadata = file
        .metadata()
        .await
        .map_err(|_| Status::failed_precondition("device credential unavailable"))?;
    if !metadata.is_file() || metadata.len() > 4096 {
        return Err(Status::failed_precondition("invalid device credential"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err(Status::failed_precondition(
                "device credential permissions are too broad",
            ));
        }
    }
    let mut contents = Zeroizing::new(Vec::new());
    (&mut file)
        .take(4097)
        .read_to_end(&mut contents)
        .await
        .map_err(|_| Status::failed_precondition("device credential unavailable"))?;
    if contents.len() > 4096 {
        return Err(Status::failed_precondition("invalid device credential"));
    }
    let credential: Credential = base::serde_json::from_slice(&contents)
        .map_err(|_| Status::failed_precondition("invalid device credential"))?;
    if credential.username.is_empty()
        || credential.password.is_empty()
        || credential.device_ips.is_empty()
    {
        return Err(Status::failed_precondition("invalid device credential"));
    }
    Ok(credential)
}

pub(crate) async fn list(directory: &Path) -> Result<Vec<String>, Status> {
    let mut entries = tokio::fs::read_dir(directory)
        .await
        .map_err(|_| Status::unavailable("credential directory unavailable"))?;
    let mut refs = Vec::new();
    while let Some(entry) = entries
        .next_entry()
        .await
        .map_err(|_| Status::unavailable("credential directory unavailable"))?
    {
        if let Ok(reference) = entry.file_name().into_string()
            && valid_ref(&reference)
            && entry.file_type().await.is_ok_and(|kind| kind.is_file())
        {
            refs.push(reference);
        }
    }
    refs.sort_unstable();
    Ok(refs)
}

pub(crate) fn directory(configured: Option<PathBuf>) -> Option<PathBuf> {
    configured.or_else(|| std::env::var_os("CREDENTIALS_DIRECTORY").map(PathBuf::from))
}
