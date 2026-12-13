//! Local IPC transport: a named pipe on Windows, a Unix socket elsewhere.
//!
//! Only the user who runs the daemon can connect. On Windows the pipe gets a
//! DACL that allows just that user (and SYSTEM) and rejects remote clients;
//! on Unix the socket lives in a `0700` folder and is `0600` itself.
//!
//! Messages are newline-delimited JSON (see [`crate::rpc`]).

use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};

use crate::paths::Paths;
use crate::rpc::{Event, Notification, Request, Response, RpcError, method};

/// Events a client keeps while waiting for replies; older ones are
/// dropped (and reported as [`Event::Lagged`]) beyond this.
pub const MAX_PENDING_EVENTS: usize = 1024;

/// Largest accepted message, to keep a misbehaving client from exhausting memory.
pub const MAX_MESSAGE_BYTES: u64 = 1024 * 1024;

/// Address of the daemon for one user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    name: String,
}

impl Endpoint {
    /// Use an explicit address (pipe name or socket path).
    pub fn new(name: impl Into<String>) -> Self {
        Self { name: name.into() }
    }

    /// The default endpoint for the given locations.
    #[cfg(windows)]
    pub fn for_paths(paths: &Paths) -> Self {
        // Pipe names are machine-wide, so scope them to the user and, for
        // portable installs, to the data folder.
        let user: String = std::env::var("USERNAME")
            .unwrap_or_default()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .collect();
        let scope = fnv1a(paths.data_dir().to_string_lossy().to_lowercase().as_bytes());
        Self::new(format!(
            r"\\.\pipe\{}-{}-{:08x}",
            crate::PRODUCT_ID,
            user,
            scope as u32
        ))
    }

    /// The default endpoint for the given locations.
    #[cfg(unix)]
    pub fn for_paths(paths: &Paths) -> Self {
        Self::new(
            paths
                .runtime_dir()
                .join("daemon.sock")
                .to_string_lossy()
                .into_owned(),
        )
    }

    pub fn as_str(&self) -> &str {
        &self.name
    }
}

impl std::fmt::Display for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.name)
    }
}

#[cfg(windows)]
fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

#[derive(Debug, Error)]
pub enum IpcError {
    #[error("the daemon is not running (no endpoint at {0})")]
    NotRunning(String),
    #[error("another daemon is already listening at {0}")]
    AlreadyRunning(String),
    #[error("message larger than {MAX_MESSAGE_BYTES} bytes")]
    TooLarge,
    #[error("connection closed")]
    Closed,
    #[error("invalid message: {0}")]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Rpc(#[from] RpcError),
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Read one newline-terminated JSON message. `Ok(None)` means clean EOF.
pub async fn read_message<R, T>(reader: &mut BufReader<R>) -> Result<Option<T>, IpcError>
where
    R: AsyncRead + Unpin,
    T: DeserializeOwned,
{
    let mut buf = Vec::new();
    let n = (&mut *reader)
        .take(MAX_MESSAGE_BYTES + 1)
        .read_until(b'\n', &mut buf)
        .await?;
    if n == 0 {
        return Ok(None);
    }
    if buf.last() != Some(&b'\n') {
        return Err(if n as u64 > MAX_MESSAGE_BYTES {
            IpcError::TooLarge
        } else {
            IpcError::Closed
        });
    }
    Ok(Some(serde_json::from_slice(&buf)?))
}

/// Write one JSON message followed by a newline.
pub async fn write_message<W, T>(writer: &mut W, msg: &T) -> Result<(), IpcError>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let mut bytes = serde_json::to_vec(msg)?;
    bytes.push(b'\n');
    writer.write_all(&bytes).await?;
    writer.flush().await?;
    Ok(())
}

/// A connected client.
#[derive(Debug)]
pub struct Client<S> {
    stream: BufReader<S>,
    next_id: AtomicU64,
    /// Events that arrived while waiting for a reply.
    events: VecDeque<Event>,
}

/// One message from the daemon: a reply or a pushed event.
enum Incoming {
    Reply(Response),
    Event(Event),
    Other,
}

fn classify(v: Value) -> Result<Incoming, IpcError> {
    if v.get("id").is_none() && v.get("method").is_some() {
        let n: Notification = serde_json::from_value(v)?;
        if n.method != method::EVENT {
            return Ok(Incoming::Other);
        }
        // An event kind this client does not know yet is skipped, so older
        // clients keep working against a newer daemon.
        return Ok(serde_json::from_value(n.params).map_or(Incoming::Other, Incoming::Event));
    }
    Ok(Incoming::Reply(serde_json::from_value(v)?))
}

impl<S: AsyncRead + AsyncWrite + Unpin> Client<S> {
    pub fn new(stream: S) -> Self {
        Self {
            stream: BufReader::new(stream),
            next_id: AtomicU64::new(1),
            events: VecDeque::new(),
        }
    }

    async fn read_incoming(&mut self) -> Result<Incoming, IpcError> {
        let v: Value = read_message(&mut self.stream)
            .await?
            .ok_or(IpcError::Closed)?;
        classify(v)
    }

    /// Call a method and wait for its result. Events that arrive first are
    /// kept for [`Client::next_event`].
    pub async fn call(&mut self, method: &str, params: Value) -> Result<Value, IpcError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        write_message(self.stream.get_mut(), &Request::new(id, method, params)).await?;
        loop {
            match self.read_incoming().await? {
                Incoming::Reply(resp) => return Ok(resp.into_result()?),
                Incoming::Event(e) => self.keep(e),
                Incoming::Other => {}
            }
        }
    }

    fn keep(&mut self, e: Event) {
        if self.events.len() >= MAX_PENDING_EVENTS {
            // Drop the oldest real events; one `lagged` marker at the front
            // tells the reader to fetch state again.
            if matches!(self.events.front(), Some(Event::Lagged { .. })) {
                self.events.remove(1);
            } else {
                self.events.pop_front();
                self.events.pop_front();
                self.events.push_front(Event::Lagged {
                    of: "client".into(),
                });
            }
        }
        self.events.push_back(e);
    }

    /// Wait for the next pushed event (after `events.subscribe`).
    ///
    /// Not cancel-safe: if the future is dropped while a message is half
    /// read (for example in `select!`), that message is lost. Give the
    /// client its own task when it must wait for other things too.
    pub async fn next_event(&mut self) -> Result<Event, IpcError> {
        if let Some(e) = self.events.pop_front() {
            return Ok(e);
        }
        loop {
            match self.read_incoming().await? {
                Incoming::Event(e) => return Ok(e),
                // A reply with no call waiting for it: nothing to deliver.
                Incoming::Reply(_) | Incoming::Other => {}
            }
        }
    }

    /// Call a method and decode its result.
    pub async fn call_as<T: DeserializeOwned>(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<T, IpcError> {
        Ok(serde_json::from_value(self.call(method, params).await?)?)
    }
}

pub use platform::{Listener, ServerStream, connect};
#[cfg(windows)]
pub use platform::{client_sid, connect_restricted, current_user_sid};

/// Pipe of the helper service that edits the hosts file (machine-wide).
#[cfg(windows)]
pub const HELPER_PIPE: &str = r"\\.\pipe\javal-env-helper";

/// Security of the helper pipe. Owner SYSTEM, so clients can tell the real
/// service from a user process that grabbed the name. SYSTEM and
/// administrators get full access. Signed-in (interactive) users may read
/// and write data but not create pipe instances: 0x12018b = FILE_GENERIC_READ |
/// FILE_WRITE_DATA | FILE_WRITE_ATTRIBUTES, without FILE_CREATE_PIPE_INSTANCE
/// (which is the FILE_APPEND_DATA bit, so clients must not ask for
/// GENERIC_WRITE; see [`connect_restricted`]).
#[cfg(windows)]
pub const HELPER_PIPE_SDDL: &str = "O:SYD:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x12018b;;;IU)";

/// SID of the LocalSystem account, the owner of the real helper pipe.
pub const LOCAL_SYSTEM_SID: &str = "S-1-5-18";

#[cfg(unix)]
mod platform {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    use std::path::Path;

    use tokio::net::{UnixListener, UnixStream};

    use super::{Client, Endpoint, IpcError};

    pub type ServerStream = UnixStream;

    /// Connect to a running daemon.
    pub async fn connect(endpoint: &Endpoint) -> Result<Client<UnixStream>, IpcError> {
        match UnixStream::connect(endpoint.as_str()).await {
            Ok(s) => Ok(Client::new(s)),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) =>
            {
                Err(IpcError::NotRunning(endpoint.to_string()))
            }
            Err(e) => Err(e.into()),
        }
    }

    #[derive(Debug)]
    pub struct Listener {
        inner: UnixListener,
        path: std::path::PathBuf,
    }

    impl Listener {
        /// Bind the endpoint. Fails if another daemon answers on it; a stale
        /// socket file left by a crash is removed.
        pub async fn bind(endpoint: &Endpoint) -> Result<Self, IpcError> {
            let path = Path::new(endpoint.as_str()).to_path_buf();
            if let Some(dir) = path.parent() {
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(dir)?;
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
            }
            if path.exists() {
                if UnixStream::connect(&path).await.is_ok() {
                    return Err(IpcError::AlreadyRunning(endpoint.to_string()));
                }
                std::fs::remove_file(&path)?;
            }
            let inner = UnixListener::bind(&path)?;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
            Ok(Self { inner, path })
        }

        pub async fn accept(&mut self) -> std::io::Result<UnixStream> {
            self.inner.accept().await.map(|(s, _)| s)
        }
    }

    impl Drop for Listener {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(windows)]
mod platform {
    use std::time::Duration;

    use tokio::net::windows::named_pipe::{
        ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
    };
    use windows_sys::Win32::Foundation::{
        ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY,
    };

    use super::{Client, Endpoint, IpcError};

    pub type ServerStream = NamedPipeServer;

    /// Connect to a pipe asking only for GENERIC_READ | FILE_WRITE_DATA, at
    /// identification level (the server learns who we are but cannot act as
    /// us). Returns the client and the SID that owns the pipe, so the caller
    /// can refuse a pipe that the expected server did not create.
    pub async fn connect_restricted(
        endpoint: &Endpoint,
    ) -> Result<(Client<NamedPipeClient>, String), IpcError> {
        for _ in 0..50 {
            match security::open_restricted(endpoint.as_str()) {
                Ok(c) => {
                    let owner = security::owner_sid(&c)?;
                    return Ok((Client::new(c), owner));
                }
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(e) if e.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) => {
                    return Err(IpcError::NotRunning(endpoint.to_string()));
                }
                Err(e) => return Err(e.into()),
            }
        }
        Err(std::io::Error::from_raw_os_error(ERROR_PIPE_BUSY as i32).into())
    }

    /// SID of the user running this process.
    pub fn current_user_sid() -> std::io::Result<String> {
        security::current_user_sid()
    }

    /// Connect to a running daemon.
    pub async fn connect(endpoint: &Endpoint) -> Result<Client<NamedPipeClient>, IpcError> {
        for _ in 0..50 {
            match ClientOptions::new().open(endpoint.as_str()) {
                Ok(c) => return Ok(Client::new(c)),
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(e) if e.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) => {
                    return Err(IpcError::NotRunning(endpoint.to_string()));
                }
                Err(e) => return Err(e.into()),
            }
        }
        Err(std::io::Error::from_raw_os_error(ERROR_PIPE_BUSY as i32).into())
    }

    #[derive(Debug)]
    pub struct Listener {
        next: NamedPipeServer,
        endpoint: Endpoint,
        security: security::PipeSecurity,
    }

    impl Listener {
        /// Create the first pipe instance. Fails if another process already
        /// owns the name, which also blocks pipe-squatting.
        pub async fn bind(endpoint: &Endpoint) -> Result<Self, IpcError> {
            Self::bind_secured(endpoint, security::PipeSecurity::current_user_only()?)
        }

        /// The helper service's pipe, secured by [`super::HELPER_PIPE_SDDL`].
        /// The helper checks who is calling with [`client_sid`].
        pub async fn bind_for_interactive_users(endpoint: &Endpoint) -> Result<Self, IpcError> {
            Self::bind_with_sddl(endpoint, super::HELPER_PIPE_SDDL).await
        }

        /// Create the first pipe instance with a security descriptor in
        /// SDDL form (tests use the helper's rules without its owner, which
        /// only SYSTEM may set).
        pub async fn bind_with_sddl(endpoint: &Endpoint, sddl: &str) -> Result<Self, IpcError> {
            Self::bind_secured(endpoint, security::PipeSecurity::from_sddl(sddl)?)
        }

        fn bind_secured(
            endpoint: &Endpoint,
            security: security::PipeSecurity,
        ) -> Result<Self, IpcError> {
            let next = create(endpoint, &security, true).map_err(|e| {
                if e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) {
                    IpcError::AlreadyRunning(endpoint.to_string())
                } else {
                    e.into()
                }
            })?;
            Ok(Self {
                next,
                endpoint: endpoint.clone(),
                security,
            })
        }

        pub async fn accept(&mut self) -> std::io::Result<NamedPipeServer> {
            if let Err(e) = self.next.connect().await {
                // A failed instance (say, a client that closed before we
                // connected) never recovers: replace it, or every later
                // accept fails the same way.
                self.next = create(&self.endpoint, &self.security, false)?;
                return Err(e);
            }
            let fresh = create(&self.endpoint, &self.security, false)?;
            Ok(std::mem::replace(&mut self.next, fresh))
        }
    }

    /// SID (`S-1-5-21-...`) of the user whose process is on the other end
    /// of a connected pipe.
    pub fn client_sid(pipe: &NamedPipeServer) -> std::io::Result<String> {
        security::client_sid(pipe)
    }

    fn create(
        endpoint: &Endpoint,
        security: &security::PipeSecurity,
        first: bool,
    ) -> std::io::Result<NamedPipeServer> {
        let mut opts = ServerOptions::new();
        opts.first_pipe_instance(first).reject_remote_clients(true);
        security.create(&opts, endpoint.as_str())
    }

    #[allow(unsafe_code)]
    mod security {
        //! Builds a security descriptor that grants access to SYSTEM and the
        //! current user only.

        use std::ffi::c_void;
        use std::ptr;

        use tokio::net::windows::named_pipe::{NamedPipeClient, NamedPipeServer, ServerOptions};
        use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree};
        use windows_sys::Win32::Security::Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            SDDL_REVISION_1,
        };
        use windows_sys::Win32::Security::{
            GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY,
            TOKEN_USER, TokenUser,
        };
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

        #[derive(Debug)]
        pub struct PipeSecurity {
            descriptor: PSECURITY_DESCRIPTOR,
        }

        // The descriptor is immutable after creation and only read by the OS.
        unsafe impl Send for PipeSecurity {}
        unsafe impl Sync for PipeSecurity {}

        impl PipeSecurity {
            pub fn current_user_only() -> std::io::Result<Self> {
                let sid = current_user_sid()?;
                Self::from_sddl(&format!("D:P(A;;GA;;;SY)(A;;GA;;;{sid})"))
            }

            pub fn from_sddl(sddl: &str) -> std::io::Result<Self> {
                let wide: Vec<u16> = sddl.encode_utf16().chain(Some(0)).collect();
                let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
                // SAFETY: `wide` is NUL-terminated; on success the OS allocates
                // `descriptor` with LocalAlloc and we free it in Drop.
                let ok = unsafe {
                    ConvertStringSecurityDescriptorToSecurityDescriptorW(
                        wide.as_ptr(),
                        SDDL_REVISION_1,
                        &mut descriptor,
                        ptr::null_mut(),
                    )
                };
                if ok == 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(Self { descriptor })
            }

            pub fn create(
                &self,
                opts: &ServerOptions,
                name: &str,
            ) -> std::io::Result<NamedPipeServer> {
                let mut attrs = SECURITY_ATTRIBUTES {
                    nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                    lpSecurityDescriptor: self.descriptor,
                    bInheritHandle: 0,
                };
                // SAFETY: `attrs` points to a valid SECURITY_ATTRIBUTES whose
                // descriptor outlives this call.
                unsafe {
                    opts.create_with_security_attributes_raw(
                        name,
                        (&mut attrs as *mut SECURITY_ATTRIBUTES).cast::<c_void>(),
                    )
                }
            }
        }

        impl Drop for PipeSecurity {
            fn drop(&mut self) {
                // SAFETY: allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
                unsafe {
                    LocalFree(self.descriptor as HLOCAL);
                }
            }
        }

        pub fn current_user_sid() -> std::io::Result<String> {
            // SAFETY: the pseudo handle of the current process needs no closing.
            unsafe { process_user_sid(GetCurrentProcess()) }
        }

        /// The caller's identity from the pipe itself (its token at
        /// identification level), not from a process id that could be reused.
        pub fn client_sid(pipe: &NamedPipeServer) -> std::io::Result<String> {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::Security::RevertToSelf;
            use windows_sys::Win32::System::Pipes::ImpersonateNamedPipeClient;
            use windows_sys::Win32::System::Threading::{GetCurrentThread, OpenThreadToken};
            // SAFETY: `pipe` is a connected pipe handle. Impersonation covers
            // only the token lookup on this thread and is reverted before any
            // other work; the token handle is closed by `token_user_sid`.
            unsafe {
                if ImpersonateNamedPipeClient(pipe.as_raw_handle() as HANDLE) == 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let mut token: HANDLE = ptr::null_mut();
                // OpenAsSelf: check access as the service, not the client.
                let opened = OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut token);
                let open_error = std::io::Error::last_os_error();
                if RevertToSelf() == 0 {
                    // Never keep running as someone else.
                    std::process::abort();
                }
                if opened == 0 {
                    return Err(open_error);
                }
                token_user_sid(token)
            }
        }

        /// Open a pipe client with GENERIC_READ | FILE_WRITE_DATA only, at
        /// identification level, for overlapped I/O (as tokio needs).
        pub fn open_restricted(name: &str) -> std::io::Result<NamedPipeClient> {
            use std::os::windows::io::RawHandle;
            use windows_sys::Win32::Foundation::{GENERIC_READ, INVALID_HANDLE_VALUE};
            use windows_sys::Win32::Storage::FileSystem::{
                CreateFileW, FILE_FLAG_OVERLAPPED, FILE_WRITE_DATA, OPEN_EXISTING,
                SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
            };
            let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
            // SAFETY: `wide` is NUL-terminated; on success we own the handle
            // and hand it to tokio, which closes it; on failure nothing is open.
            unsafe {
                let handle = CreateFileW(
                    wide.as_ptr(),
                    GENERIC_READ | FILE_WRITE_DATA,
                    0,
                    ptr::null(),
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                    ptr::null_mut(),
                );
                if handle == INVALID_HANDLE_VALUE {
                    return Err(std::io::Error::last_os_error());
                }
                NamedPipeClient::from_raw_handle(handle as RawHandle).inspect_err(|_| {
                    CloseHandle(handle);
                })
            }
        }

        /// SID string of the owner of a pipe (or any kernel object handle).
        pub fn owner_sid(
            object: &impl std::os::windows::io::AsRawHandle,
        ) -> std::io::Result<String> {
            use windows_sys::Win32::Foundation::{ERROR_SUCCESS, HANDLE};
            use windows_sys::Win32::Security::Authorization::{GetSecurityInfo, SE_KERNEL_OBJECT};
            use windows_sys::Win32::Security::{OWNER_SECURITY_INFORMATION, PSID};
            let mut owner: PSID = ptr::null_mut();
            let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
            // SAFETY: the handle is open for READ_CONTROL (GENERIC_READ);
            // `owner` points into `descriptor`, which we free after copying.
            unsafe {
                let rc = GetSecurityInfo(
                    object.as_raw_handle() as HANDLE,
                    SE_KERNEL_OBJECT,
                    OWNER_SECURITY_INFORMATION,
                    &mut owner,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                    &mut descriptor,
                );
                if rc != ERROR_SUCCESS {
                    return Err(std::io::Error::from_raw_os_error(rc as i32));
                }
                let sid = sid_string(owner);
                LocalFree(descriptor as HLOCAL);
                sid
            }
        }

        /// # Safety
        /// `sid` must point to a valid SID.
        unsafe fn sid_string(sid: windows_sys::Win32::Security::PSID) -> std::io::Result<String> {
            // SAFETY: the caller guarantees `sid`; the string Windows
            // allocates is NUL-terminated and freed after copying.
            unsafe {
                let mut wide: *mut u16 = ptr::null_mut();
                if ConvertSidToStringSidW(sid, &mut wide) == 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let mut n = 0;
                while *wide.add(n) != 0 {
                    n += 1;
                }
                let s = String::from_utf16_lossy(std::slice::from_raw_parts(wide, n));
                LocalFree(wide as HLOCAL);
                Ok(s)
            }
        }

        /// # Safety
        /// `process` must be a valid process handle with query access.
        unsafe fn process_user_sid(process: HANDLE) -> std::io::Result<String> {
            let mut token: HANDLE = ptr::null_mut();
            // SAFETY: the caller guarantees `process`; `token` is closed by
            // `token_user_sid`.
            unsafe {
                if OpenProcessToken(process, TOKEN_QUERY, &mut token) == 0 {
                    return Err(std::io::Error::last_os_error());
                }
                token_user_sid(token)
            }
        }

        /// SID string of a token's user. Closes `token`.
        ///
        /// # Safety
        /// `token` must be a valid token handle with TOKEN_QUERY access.
        unsafe fn token_user_sid(token: HANDLE) -> std::io::Result<String> {
            // SAFETY: standard token query sequence; every handle and buffer
            // is checked and released before returning.
            unsafe {
                let mut len = 0u32;
                GetTokenInformation(token, TokenUser, ptr::null_mut(), 0, &mut len);
                // u64 storage keeps the buffer aligned for TOKEN_USER.
                let mut buf = vec![0u64; (len as usize).div_ceil(8)];
                let ok =
                    GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), len, &mut len);
                let error = std::io::Error::last_os_error();
                CloseHandle(token);
                if ok == 0 {
                    return Err(error);
                }
                let user = &*(buf.as_ptr().cast::<TOKEN_USER>());
                sid_string(user.User.Sid)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc::Id;

    #[tokio::test]
    async fn framing_round_trip_and_limits() {
        let (a, b) = tokio::io::duplex(4096);
        let mut reader = BufReader::new(b);
        let mut writer = a;
        let req = Request::new(1, "daemon.ping", Value::Null);
        write_message(&mut writer, &req).await.expect("write");
        let got: Request = read_message(&mut reader)
            .await
            .expect("read")
            .expect("message");
        assert_eq!(got.id, Id::Num(1));
        drop(writer);
        let eof: Option<Request> = read_message(&mut reader).await.expect("eof");
        assert!(eof.is_none());
    }

    #[tokio::test]
    async fn client_keeps_events_that_arrive_before_a_reply() {
        let (a, b) = tokio::io::duplex(4096);
        let mut client = Client::new(a);
        let server = tokio::spawn(async move {
            let mut reader = BufReader::new(b);
            let req: Request = read_message(&mut reader)
                .await
                .expect("read")
                .expect("request");
            let w = reader.get_mut();
            let ev = Event::Log {
                service: "nginx".into(),
                lines: vec!["one".into()],
            };
            write_message(w, &Notification::event(&ev).expect("encode"))
                .await
                .expect("event");
            // An unknown event kind is skipped.
            let odd = serde_json::json!({"jsonrpc": "2.0", "method": "event",
                                         "params": {"topic": "future"}});
            write_message(w, &odd).await.expect("odd");
            write_message(w, &Response::ok(req.id, serde_json::json!("pong")))
                .await
                .expect("reply");
            let ev2 = Event::Lagged {
                of: "metrics".into(),
            };
            write_message(w, &Notification::event(&ev2).expect("encode"))
                .await
                .expect("event2");
        });
        let got = client.call("daemon.ping", Value::Null).await.expect("call");
        assert_eq!(got, serde_json::json!("pong"));
        let first = client.next_event().await.expect("first");
        assert!(matches!(first, Event::Log { ref service, .. } if service == "nginx"));
        let second = client.next_event().await.expect("second");
        assert_eq!(
            second,
            Event::Lagged {
                of: "metrics".into()
            }
        );
        server.await.expect("server");
    }

    #[test]
    fn pending_events_are_capped_with_one_lagged_marker() {
        let (a, _b) = tokio::io::duplex(64);
        let mut client = Client::new(a);
        for i in 0..(MAX_PENDING_EVENTS + 10) {
            client.keep(Event::Log {
                service: "nginx".into(),
                lines: vec![i.to_string()],
            });
        }
        assert_eq!(client.events.len(), MAX_PENDING_EVENTS);
        assert_eq!(
            client.events[0],
            Event::Lagged {
                of: "client".into()
            }
        );
        assert!(!matches!(client.events[1], Event::Lagged { .. }));
        let Some(Event::Log { lines, .. }) = client.events.back() else {
            panic!("last is a log event");
        };
        assert_eq!(lines[0], (MAX_PENDING_EVENTS + 9).to_string());
    }

    #[tokio::test]
    async fn oversized_message_is_rejected() {
        let (mut a, b) = tokio::io::duplex(64 * 1024);
        let mut reader = BufReader::new(b);
        let writer = tokio::spawn(async move {
            let chunk = vec![b'x'; 64 * 1024];
            for _ in 0..20 {
                if a.write_all(&chunk).await.is_err() {
                    break;
                }
            }
        });
        let res: Result<Option<Value>, _> = read_message(&mut reader).await;
        assert!(matches!(res, Err(IpcError::TooLarge)));
        drop(reader);
        let _ = writer.await;
    }
}
