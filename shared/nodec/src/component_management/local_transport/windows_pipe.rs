use super::valid_pipe_endpoint;
use base::tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::windows::named_pipe::{
        ClientOptions, NamedPipeClient, NamedPipeServer, PipeMode, ServerOptions,
    },
    sync::{Mutex, OwnedSemaphorePermit, Semaphore},
};
use base::tokio_util::sync::CancellationToken;
use std::{
    ffi::c_void,
    io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_PIPE_BUSY, LocalFree},
    Security::{
        Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            SDDL_REVISION_1,
        },
        GetTokenInformation, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
    },
    Storage::FileSystem::SECURITY_IDENTIFICATION,
    System::{
        Pipes::GetNamedPipeServerProcessId,
        Threading::{GetCurrentProcess, OpenProcessToken},
    },
};

const MAX_PIPE_INSTANCES: u32 = 16;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
pub type LocalStream = NamedPipeClient;

pub async fn connect_stream(path: &Path) -> io::Result<LocalStream> {
    if !valid_pipe_endpoint(path) {
        return Err(invalid_endpoint());
    }
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    loop {
        match ClientOptions::new()
            .pipe_mode(PipeMode::Byte)
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .open(path)
        {
            Err(error)
                if error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32)
                    && Instant::now() < deadline =>
            {
                base::tokio::time::sleep(Duration::from_millis(10)).await;
            }
            result => return result,
        }
    }
}

pub fn peer_pid(stream: &LocalStream) -> io::Result<u32> {
    let mut pid = 0;
    // The borrowed handle stays live for the duration of this OS query.
    if unsafe { GetNamedPipeServerProcessId(stream.as_raw_handle(), &mut pid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if pid == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "management peer PID unavailable",
        ));
    }
    Ok(pid)
}

pub struct OwnedLocalListener {
    state: Arc<ListenerState>,
}

struct ListenerState {
    path: PathBuf,
    security_sddl: Vec<u16>,
    pending: Mutex<Option<NamedPipeServer>>,
    capacity: Arc<Semaphore>,
    cancel: CancellationToken,
}

impl OwnedLocalListener {
    pub async fn bind(path: &Path) -> base::exception::GlobalResult<Self> {
        if !valid_pipe_endpoint(path) {
            return Err(global_io(invalid_endpoint()));
        }
        let sid = current_user_sid().map_err(global_io)?;
        let security_sddl: Vec<u16> = format!("D:P(A;;GA;;;SY)(A;;GA;;;{sid})\0")
            .encode_utf16()
            .collect();
        let pending = create_server(path, &security_sddl, true).map_err(global_io)?;
        Ok(Self {
            state: Arc::new(ListenerState {
                path: path.to_path_buf(),
                security_sddl,
                pending: Mutex::new(Some(pending)),
                capacity: Arc::new(Semaphore::new((MAX_PIPE_INSTANCES - 1) as usize)),
                cancel: CancellationToken::new(),
            }),
        })
    }

    pub fn incoming(
        &self,
    ) -> impl base::futures::Stream<Item = io::Result<LocalServerStream>> + Send + 'static {
        base::futures::stream::unfold(self.state.clone(), |state| async move {
            let capacity = state.capacity.clone();
            let permit = base::tokio::select! {
                _ = state.cancel.cancelled() => return None,
                permit = capacity.acquire_owned() => permit.ok()?,
            };
            let mut pending = state.pending.lock().await;
            let server = pending.as_ref()?;
            let result = base::tokio::select! {
                _ = state.cancel.cancelled() => {
                    pending.take();
                    return None;
                }
                result = server.connect() => result,
            };
            if let Err(error) = result {
                pending.take();
                state.cancel.cancel();
                drop(pending);
                return Some((Err(error), state));
            }
            let server = pending
                .take()
                .expect("connected management pipe is still pending");
            let next = base::tokio::select! {
                _ = state.cancel.cancelled() => return None,
                next = create_next_server(&state) => next,
            };
            match next {
                Ok(next) => *pending = Some(next),
                Err(error) => {
                    state.cancel.cancel();
                    drop(pending);
                    return Some((Err(error), state));
                }
            }
            drop(pending);
            Some((
                Ok(LocalServerStream {
                    pipe: server,
                    _permit: permit,
                }),
                state,
            ))
        })
    }

    pub fn cleanup(self) -> base::exception::GlobalResult<()> {
        self.close();
        Ok(())
    }

    fn close(&self) {
        self.state.cancel.cancel();
        if let Ok(mut pending) = self.state.pending.try_lock() {
            pending.take();
        }
    }
}

impl Drop for OwnedLocalListener {
    fn drop(&mut self) {
        self.close();
    }
}

pub struct LocalServerStream {
    pipe: NamedPipeServer,
    _permit: OwnedSemaphorePermit,
}

impl tonic::transport::server::Connected for LocalServerStream {
    type ConnectInfo = ();
    fn connect_info(&self) {}
}

impl AsyncRead for LocalServerStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.pipe).poll_read(cx, buffer)
    }
}

impl AsyncWrite for LocalServerStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.pipe).poll_write(cx, buffer)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.pipe).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.pipe).poll_shutdown(cx)
    }
}

async fn create_next_server(state: &ListenerState) -> io::Result<NamedPipeServer> {
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    loop {
        match create_server(&state.path, &state.security_sddl, false) {
            // Tokio may defer closing a dropped pipe while cancelled I/O completes.
            Err(error)
                if error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32)
                    && Instant::now() < deadline =>
            {
                base::tokio::time::sleep(Duration::from_millis(10)).await;
            }
            result => return result,
        }
    }
}
fn create_server(path: &Path, security_sddl: &[u16], first: bool) -> io::Result<NamedPipeServer> {
    let mut descriptor = std::ptr::null_mut();
    // The terminated SDDL remains live for conversion; LocalFree owns its result.
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            security_sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let descriptor = LocalMemory(descriptor);
    let mut attributes = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: 0,
    };
    // Both SECURITY_ATTRIBUTES and its descriptor outlive CreateNamedPipe's call.
    unsafe {
        ServerOptions::new()
            .pipe_mode(PipeMode::Byte)
            .reject_remote_clients(true)
            .first_pipe_instance(first)
            .max_instances(MAX_PIPE_INSTANCES as usize)
            .create_with_security_attributes_raw(
                path,
                (&mut attributes as *mut SECURITY_ATTRIBUTES).cast(),
            )
    }
}

fn current_user_sid() -> io::Result<String> {
    let mut token = std::ptr::null_mut();
    // OpenProcessToken returns an owned handle only after successful completion.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    let mut required = 0;
    // This sizing call intentionally has no output buffer.
    unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            std::ptr::null_mut(),
            0,
            &mut required,
        )
    };
    if required == 0
        || io::Error::last_os_error().raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32)
    {
        return Err(io::Error::last_os_error());
    }
    let mut buffer = vec![0usize; (required as usize).div_ceil(std::mem::size_of::<usize>())];
    // usize storage supplies TOKEN_USER alignment and at least the requested size.
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            buffer.as_mut_ptr().cast(),
            required,
            &mut required,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
    sid_string(user.User.Sid)
}

fn sid_string(sid: *mut c_void) -> io::Result<String> {
    let mut string = std::ptr::null_mut();
    // The SID came from a live token/ACL; the returned UTF-16 string is OS-owned.
    if unsafe { ConvertSidToStringSidW(sid, &mut string) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let allocation = LocalMemory(string.cast());
    let mut length = 0;
    // ConvertSidToStringSidW guarantees a NUL-terminated allocation.
    while unsafe { *string.add(length) } != 0 {
        length += 1;
    }
    let result = String::from_utf16(unsafe { std::slice::from_raw_parts(string, length) })
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid Windows SID encoding"));
    drop(allocation);
    result
}

struct LocalMemory(*mut c_void);
impl Drop for LocalMemory {
    fn drop(&mut self) {
        // Every instance wraps one allocation returned by the LocalAlloc API family.
        unsafe { LocalFree(self.0) };
    }
}

fn invalid_endpoint() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "management endpoint must be a local named pipe",
    )
}
fn global_io(error: io::Error) -> base::exception::GlobalError {
    base::exception::GlobalError::from_external_error(error, |_| {})
}

#[cfg(test)]
mod tests {
    use super::*;
    use base::{
        futures::StreamExt,
        tokio::io::{AsyncReadExt, AsyncWriteExt},
    };
    use std::sync::atomic::{AtomicU64, Ordering};
    use windows_sys::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACL_SIZE_INFORMATION, AclSizeInformation,
        Authorization::{GetSecurityInfo, SE_KERNEL_OBJECT},
        CreateRestrictedToken, CreateWellKnownSid, DACL_SECURITY_INFORMATION,
        DISABLE_MAX_PRIVILEGE, GetAce, GetAclInformation, GetSecurityDescriptorControl,
        ImpersonateLoggedOnUser, RevertToSelf, SE_DACL_PROTECTED, SID_AND_ATTRIBUTES,
        TOKEN_DUPLICATE, TOKEN_IMPERSONATE, WinWorldSid,
    };

    static NEXT_PIPE: AtomicU64 = AtomicU64::new(0);
    fn pipe_name(label: &str) -> PathBuf {
        PathBuf::from(format!(
            r"\\.\pipe\gmv-test-{}-{}-{label}",
            std::process::id(),
            NEXT_PIPE.fetch_add(1, Ordering::Relaxed)
        ))
    }

    async fn rebind_after_close(path: &Path) -> OwnedLocalListener {
        base::tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(listener) = OwnedLocalListener::bind(path).await {
                    return listener;
                }
                base::tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("closed pipe namespace was not released")
    }
    #[base::tokio::test]
    async fn named_pipe_duplex_pid_exclusive_bind_and_restart() {
        let path = pipe_name("duplex");
        let listener = OwnedLocalListener::bind(&path).await.unwrap();
        assert!(OwnedLocalListener::bind(&path).await.is_err());
        let mut incoming = Box::pin(listener.incoming());
        let mut client = connect_stream(&path).await.unwrap();
        let mut server = incoming.next().await.unwrap().unwrap();
        assert_eq!(peer_pid(&client).unwrap(), std::process::id());
        assert_eq!(server.pipe.info().unwrap().mode, PipeMode::Byte);
        assert_eq!(
            server.pipe.info().unwrap().max_instances,
            MAX_PIPE_INSTANCES
        );
        client.write_all(b"management request").await.unwrap();
        let mut request = [0; 18];
        server.read_exact(&mut request).await.unwrap();
        assert_eq!(&request, b"management request");
        server.write_all(b"reply").await.unwrap();
        let mut reply = [0; 5];
        client.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"reply");
        drop(client);
        drop(server);
        listener.cleanup().unwrap();
        assert!(
            base::tokio::time::timeout(Duration::from_secs(1), incoming.next())
                .await
                .unwrap()
                .is_none()
        );
        rebind_after_close(&path).await.cleanup().unwrap();
    }

    #[base::tokio::test]
    async fn named_pipe_concurrent_connections_are_bounded_and_distinct() {
        const CLIENTS: u32 = 24;
        let path = pipe_name("concurrent");
        let listener = OwnedLocalListener::bind(&path).await.unwrap();
        let incoming = listener.incoming();
        let accept = base::tokio::spawn(async move {
            let mut incoming = Box::pin(incoming);
            let mut requests = Vec::new();
            for _ in 0..CLIENTS {
                let mut stream = incoming.next().await.unwrap().unwrap();
                requests.push(base::tokio::spawn(async move {
                    let mut bytes = [0; 4];
                    stream.read_exact(&mut bytes).await.unwrap();
                    stream.write_all(&bytes).await.unwrap();
                }));
            }
            for request in requests {
                request.await.unwrap();
            }
        });
        let clients = (0..CLIENTS).map(|id| {
            let path = path.clone();
            async move {
                let mut stream = connect_stream(&path).await.unwrap();
                stream.write_all(&id.to_le_bytes()).await.unwrap();
                let mut bytes = [0; 4];
                stream.read_exact(&mut bytes).await.unwrap();
                assert_eq!(u32::from_le_bytes(bytes), id);
            }
        });
        base::tokio::time::timeout(
            Duration::from_secs(10),
            base::futures::future::join_all(clients),
        )
        .await
        .unwrap();
        accept.await.unwrap();
        listener.cleanup().unwrap();
    }

    #[base::tokio::test]
    async fn named_pipe_capacity_waits_and_recovers_after_a_connection_closes() {
        let path = pipe_name("capacity");
        let listener = OwnedLocalListener::bind(&path).await.unwrap();
        let mut incoming = Box::pin(listener.incoming());
        let mut active = Vec::new();
        for _ in 0..MAX_PIPE_INSTANCES - 1 {
            let client = connect_stream(&path).await.unwrap();
            let server = incoming.next().await.unwrap().unwrap();
            active.push((client, server));
        }
        let waiting = connect_stream(&path).await.unwrap();
        assert!(
            base::tokio::time::timeout(Duration::from_millis(50), incoming.next())
                .await
                .is_err()
        );
        assert!(
            base::tokio::time::timeout(Duration::from_millis(50), connect_stream(&path))
                .await
                .is_err()
        );
        drop(active.pop());
        let resumed = base::tokio::time::timeout(Duration::from_secs(1), incoming.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(peer_pid(&waiting).unwrap(), std::process::id());
        drop(waiting);
        drop(resumed);
        drop(active);
        listener.cleanup().unwrap();
        drop(incoming);
        rebind_after_close(&path).await.cleanup().unwrap();
    }
    #[base::tokio::test]
    async fn named_pipe_pending_client_disconnect_does_not_stop_accepting() {
        let path = pipe_name("pending-disconnect");
        let listener = OwnedLocalListener::bind(&path).await.unwrap();
        let abandoned = connect_stream(&path).await.unwrap();
        drop(abandoned);
        base::tokio::time::sleep(Duration::from_millis(20)).await;
        let mut incoming = Box::pin(listener.incoming());
        let next_path = path.clone();
        let client = base::tokio::spawn(async move {
            let mut client = connect_stream(&next_path).await.unwrap();
            client.write_all(b"q").await.unwrap();
            let mut response = [0; 1];
            client.read_exact(&mut response).await.unwrap();
            assert_eq!(&response, b"a");
        });
        base::tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let mut server = incoming.next().await.unwrap().unwrap();
                let mut request = [0; 1];
                if server.read_exact(&mut request).await.is_ok() {
                    assert_eq!(&request, b"q");
                    server.write_all(b"a").await.unwrap();
                    break;
                }
            }
        })
        .await
        .unwrap();
        client.await.unwrap();
        listener.cleanup().unwrap();
    }
    #[base::tokio::test]
    async fn named_pipe_dacl_only_allows_current_user_and_system() {
        let path = pipe_name("dacl");
        let listener = OwnedLocalListener::bind(&path).await.unwrap();
        let pending = listener.state.pending.lock().await;
        let pipe = pending.as_ref().unwrap();
        let mut descriptor = std::ptr::null_mut();
        let mut acl = std::ptr::null_mut();
        let status = unsafe {
            GetSecurityInfo(
                pipe.as_raw_handle(),
                SE_KERNEL_OBJECT,
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut acl,
                std::ptr::null_mut(),
                &mut descriptor,
            )
        };
        assert_eq!(status, 0);
        let _descriptor = LocalMemory(descriptor);
        assert!(!acl.is_null());
        let mut control = 0;
        let mut revision = 0;
        assert_ne!(
            unsafe { GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) },
            0
        );
        assert_ne!(control & SE_DACL_PROTECTED, 0);
        let mut info: ACL_SIZE_INFORMATION = unsafe { std::mem::zeroed() };
        assert_ne!(
            unsafe {
                GetAclInformation(
                    acl,
                    (&mut info as *mut ACL_SIZE_INFORMATION).cast(),
                    std::mem::size_of_val(&info) as u32,
                    AclSizeInformation,
                )
            },
            0
        );
        assert_eq!(info.AceCount, 2);
        let current = current_user_sid().unwrap();
        let mut current_found = false;
        let mut system_found = false;
        for index in 0..info.AceCount {
            let mut ace = std::ptr::null_mut();
            assert_ne!(unsafe { GetAce(acl, index, &mut ace) }, 0);
            let ace = unsafe { &*ace.cast::<ACCESS_ALLOWED_ACE>() };
            assert_eq!(ace.Header.AceType, 0);
            let sid = sid_string((&ace.SidStart as *const u32).cast_mut().cast()).unwrap();
            assert!(
                sid == current || sid == "S-1-5-18",
                "unexpected principal in management DACL"
            );
            current_found |= sid == current;
            system_found |= sid == "S-1-5-18";
        }
        assert!(current_found && system_found);
        drop(pending);
        listener.cleanup().unwrap();
    }

    #[base::tokio::test]
    async fn restricted_windows_client_cannot_connect() {
        let path = pipe_name("restricted");
        let listener = OwnedLocalListener::bind(&path).await.unwrap();
        let mut token = std::ptr::null_mut();
        assert_ne!(
            unsafe {
                OpenProcessToken(
                    GetCurrentProcess(),
                    TOKEN_QUERY | TOKEN_DUPLICATE | TOKEN_IMPERSONATE,
                    &mut token,
                )
            },
            0
        );
        let token = unsafe { OwnedHandle::from_raw_handle(token) };
        let mut world_sid = [0usize; 16];
        let mut size = std::mem::size_of_val(&world_sid) as u32;
        assert_ne!(
            unsafe {
                CreateWellKnownSid(
                    WinWorldSid,
                    std::ptr::null_mut(),
                    world_sid.as_mut_ptr().cast(),
                    &mut size,
                )
            },
            0
        );
        let restricted_sid = SID_AND_ATTRIBUTES {
            Sid: world_sid.as_mut_ptr().cast(),
            Attributes: 0,
        };
        let mut restricted = std::ptr::null_mut();
        assert_ne!(
            unsafe {
                CreateRestrictedToken(
                    token.as_raw_handle(),
                    DISABLE_MAX_PRIVILEGE,
                    0,
                    std::ptr::null(),
                    0,
                    std::ptr::null(),
                    1,
                    &restricted_sid,
                    &mut restricted,
                )
            },
            0
        );
        let restricted = unsafe { OwnedHandle::from_raw_handle(restricted) };
        let runtime = base::tokio::runtime::Handle::current();
        std::thread::spawn(move || {
            let _runtime = runtime.enter();
            assert_ne!(
                unsafe { ImpersonateLoggedOnUser(restricted.as_raw_handle()) },
                0
            );
            let result = ClientOptions::new().open(&path);
            let reverted = unsafe { RevertToSelf() };
            assert_ne!(reverted, 0);
            assert!(
                matches!(result, Err(error) if error.kind() == io::ErrorKind::PermissionDenied)
            );
        })
        .join()
        .unwrap();
        listener.cleanup().unwrap();
    }

    #[base::tokio::test]
    async fn named_pipe_rejects_remote_and_file_endpoints_without_fallback() {
        for path in [
            r"\\remote\pipe\gmv-guard",
            r"C:\gmv\guard.sock",
            "http://127.0.0.1:18080",
        ] {
            let error = match connect_stream(Path::new(path)).await {
                Ok(_) => panic!("invalid endpoint connected"),
                Err(error) => error,
            };
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            assert!(OwnedLocalListener::bind(Path::new(path)).await.is_err());
        }
        assert!(connect_stream(&pipe_name("missing")).await.is_err());
    }

    #[base::tokio::test]
    async fn named_pipe_serves_existing_component_grpc_and_cancels() {
        use crate::component_management::{UnsupportedDrainOwner, serve_local};
        use gmv_protocol::component_management::v1::{
            ComponentProbeRequest, component_management_client::ComponentManagementClient,
        };
        let path = pipe_name("grpc");
        let cancel = CancellationToken::new();
        let server_cancel = cancel.clone();
        let server_path = path.clone();
        let server = base::tokio::spawn(async move {
            serve_local(
                &server_path,
                Arc::new(UnsupportedDrainOwner::new("guard".to_owned())),
                server_cancel,
            )
            .await
        });
        let channel = base::tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let socket = path.clone();
                let channel = tonic::transport::Endpoint::from_static("http://[::]:50051")
                    .connect_with_connector(tower::service_fn(move |_| {
                        let socket = socket.clone();
                        async move {
                            connect_stream(&socket)
                                .await
                                .map(hyper_util::rt::TokioIo::new)
                        }
                    }))
                    .await;
                if let Ok(channel) = channel {
                    break channel;
                }
                base::tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let mut client = ComponentManagementClient::new(channel);
        let response = client
            .probe(ComponentProbeRequest {
                operation_id: "windows-native-probe".to_owned(),
                component_id: "guard".to_owned(),
                readiness_contract_version: 1,
                deadline_epoch_ms: i64::MAX,
            })
            .await
            .unwrap()
            .into_inner();
        assert_eq!(response.operation_id, "windows-native-probe");
        assert_eq!(response.component_id, "guard");
        assert_eq!(response.stable_error_code, "component_probe_unsupported");
        cancel.cancel();
        drop(client);
        base::tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        rebind_after_close(&path).await.cleanup().unwrap();
    }
}
