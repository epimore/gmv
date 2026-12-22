#[cfg(unix)]
use std::io;
use std::path::Path;

#[cfg(unix)]
pub use super::OwnedUdsListener as OwnedLocalListener;
#[cfg(unix)]
pub type LocalStream = base::tokio::net::UnixStream;

#[cfg(windows)]
mod windows_pipe;
#[cfg(windows)]
pub use windows_pipe::{LocalStream, OwnedLocalListener, connect_stream, peer_pid};

pub fn valid_management_endpoint(path: &Path) -> bool {
    #[cfg(unix)]
    {
        path.is_absolute()
            && !path.components().any(|part| {
                matches!(
                    part,
                    std::path::Component::CurDir | std::path::Component::ParentDir
                )
            })
    }
    #[cfg(windows)]
    {
        valid_pipe_endpoint(path)
    }
}

#[cfg(any(windows, test))]
fn valid_pipe_endpoint(path: &Path) -> bool {
    let Some(name) = path
        .to_str()
        .and_then(|value| value.strip_prefix(r"\\.\pipe\"))
    else {
        return false;
    };
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        && name != "."
        && name != ".."
}

#[cfg(unix)]
pub async fn connect_stream(path: &Path) -> io::Result<LocalStream> {
    LocalStream::connect(path).await
}

#[cfg(unix)]
pub fn peer_pid(stream: &LocalStream) -> io::Result<u32> {
    stream
        .peer_cred()?
        .pid()
        .and_then(|pid| pid.try_into().ok())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                "management peer PID unavailable",
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_management_endpoint_is_local_and_bounded() {
        for name in [r"\\.\pipe\gmv-guard-management", r"\\.\pipe\gmv_avai.1"] {
            assert!(valid_pipe_endpoint(Path::new(name)));
        }
        for name in [
            "",
            "/run/gmv/guard.sock",
            "./guard.sock",
            "http://127.0.0.1:18080",
            r"C:\gmv\guard.sock",
            r"\\remote\pipe\guard",
            r"\\.\pipe\",
            r"\\.\pipe\..",
            r"\\.\pipe\guard\nested",
            r"\\.\pipe\guard/escape",
            r"\\.\pipe\guard:name",
            r"\\.\pipe\guard name",
            r"\\.\pipe\模型",
        ] {
            assert!(
                !valid_pipe_endpoint(Path::new(name)),
                "accepted invalid endpoint"
            );
        }
        assert!(!valid_pipe_endpoint(Path::new(&format!(
            r"\\.\pipe\{}",
            "a".repeat(129)
        ))));
    }

    #[cfg(unix)]
    #[test]
    fn unix_management_endpoint_retains_absolute_path_contract() {
        assert!(valid_management_endpoint(Path::new(
            "/run/gmv/guard-management.sock"
        )));
        assert!(!valid_management_endpoint(Path::new("./run/guard.sock")));
        assert!(!valid_management_endpoint(Path::new("/run/../guard.sock")));
        assert!(!valid_management_endpoint(Path::new(r"\\.\pipe\guard")));
    }
}
