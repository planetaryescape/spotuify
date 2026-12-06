//! Cross-platform IPC stream abstraction.
//!
//! Unix builds use Unix-domain sockets. Windows builds use Tokio named
//! pipes behind the same async read/write stream type so the daemon,
//! CLI, and MCP bridge share one codec path.

#[cfg(unix)]
use std::{io, path::Path};

use tokio::io::{AsyncRead, AsyncWrite};

pub trait IpcReadWrite: AsyncRead + AsyncWrite + Unpin + Send {}

impl<T> IpcReadWrite for T where T: AsyncRead + AsyncWrite + Unpin + Send {}

pub type IpcStream = Box<dyn IpcReadWrite>;

#[cfg(unix)]
pub struct IpcListener {
    inner: tokio::net::UnixListener,
    /// uid that owns the socket file — i.e. the daemon's own uid, since
    /// it just created the socket. Peers connecting as a different uid
    /// are rejected on accept (defense in depth on top of the 0600
    /// socket perms). `None` only if we couldn't stat the socket, in
    /// which case the file permissions remain the sole gate.
    expected_uid: Option<u32>,
}

#[cfg(unix)]
impl IpcListener {
    pub fn bind(path: &Path) -> io::Result<Self> {
        let inner = tokio::net::UnixListener::bind(path)?;
        // Capture the socket owner's uid without libc/geteuid — the
        // workspace denies unsafe, and the daemon owns the socket it
        // just bound, so its owner uid is our own uid.
        let expected_uid = std::fs::metadata(path)
            .map(|meta| std::os::unix::fs::MetadataExt::uid(&meta))
            .ok();
        Ok(Self {
            inner,
            expected_uid,
        })
    }

    pub async fn accept(&mut self) -> io::Result<IpcStream> {
        loop {
            let (stream, _) = self.inner.accept().await?;
            let Some(expected) = self.expected_uid else {
                // Couldn't determine our uid; rely on the 0600 socket.
                return Ok(Box::new(stream));
            };
            match stream.peer_cred() {
                Ok(cred) if cred.uid() == expected => return Ok(Box::new(stream)),
                Ok(cred) => {
                    tracing::warn!(
                        peer_uid = cred.uid(),
                        expected_uid = expected,
                        "rejecting IPC connection from a different uid"
                    );
                }
                Err(err) if err.raw_os_error() == Some(57) => {
                    // ENOTCONN: the peer connected and hung up before we
                    // could read credentials — that's the documented
                    // connect-then-drop health probe every client uses
                    // (launcher socket_accepts_connections, macOS app
                    // probe). 5.7k WARNs/day of this buried real
                    // warnings; it's routine, not a security event.
                    tracing::debug!("IPC peer disconnected before credential check");
                }
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "failed to read IPC peer credentials; rejecting connection"
                    );
                }
            }
            // Reject: drop the stream and keep accepting.
        }
    }
}

#[cfg(unix)]
pub async fn connect(path: &Path) -> io::Result<IpcStream> {
    tokio::net::UnixStream::connect(path)
        .await
        .map(|stream| Box::new(stream) as IpcStream)
}

#[cfg(windows)]
pub use windows::{connect, IpcListener};

#[cfg(windows)]
#[allow(unsafe_code)]
mod windows {
    use std::io;
    use std::mem::{size_of, MaybeUninit};
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::path::{Path, PathBuf};
    use std::ptr::{null_mut, NonNull};
    use std::time::Duration;

    use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions};
    use windows_sys::Win32::Foundation::{BOOL, ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY, HANDLE};
    use windows_sys::Win32::Security::{
        AddAccessAllowedAce, EqualSid, GetTokenInformation, InitializeAcl,
        InitializeSecurityDescriptor, SetSecurityDescriptorDacl, TokenUser, ACCESS_ALLOWED_ACE,
        ACL, ACL_REVISION, PSID, SECURITY_ATTRIBUTES, SECURITY_DESCRIPTOR, SECURITY_MAX_SID_SIZE,
        TOKEN_QUERY, TOKEN_USER,
    };
    use windows_sys::Win32::Storage::FileSystem::FILE_ALL_ACCESS;
    use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;
    use windows_sys::Win32::System::SystemServices::SECURITY_DESCRIPTOR_REVISION;
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    use super::IpcStream;

    const ACL_BYTES: usize = size_of::<ACL>() + size_of::<ACCESS_ALLOWED_ACE>() - size_of::<u32>()
        + SECURITY_MAX_SID_SIZE as usize;
    type UserAcl = [u32; ACL_BYTES.div_ceil(size_of::<u32>())];

    pub struct IpcListener {
        path: PathBuf,
        pending: NamedPipeServer,
        acl: UserAcl,
    }

    impl IpcListener {
        pub fn bind(path: &Path) -> io::Result<Self> {
            let mut acl = UserAcl::default();
            with_user_sid(unsafe { GetCurrentProcess() }, |sid| {
                let acl_ptr = acl.as_mut_ptr().cast();
                win32_result(unsafe { InitializeAcl(acl_ptr, ACL_BYTES as u32, ACL_REVISION) })?;
                win32_result(unsafe {
                    AddAccessAllowedAce(acl_ptr, ACL_REVISION, FILE_ALL_ACCESS, sid)
                })
            })?;
            let pending = create_server(path, &acl, true)?;
            Ok(Self {
                path: path.to_path_buf(),
                pending,
                acl,
            })
        }

        pub async fn accept(&mut self) -> io::Result<IpcStream> {
            self.pending.connect().await?;
            let next = create_server(&self.path, &self.acl, false)?;
            let connected = std::mem::replace(&mut self.pending, next);
            Ok(Box::new(connected))
        }
    }

    fn create_server(path: &Path, acl: &UserAcl, first: bool) -> io::Result<NamedPipeServer> {
        let mut descriptor = MaybeUninit::<SECURITY_DESCRIPTOR>::uninit();
        let descriptor = descriptor.as_mut_ptr().cast();
        win32_result(unsafe {
            InitializeSecurityDescriptor(descriptor, SECURITY_DESCRIPTOR_REVISION)
        })?;
        win32_result(unsafe { SetSecurityDescriptorDacl(descriptor, 1, acl.as_ptr().cast(), 0) })?;
        let mut attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        unsafe {
            ServerOptions::new()
                .first_pipe_instance(first)
                .create_with_security_attributes_raw(
                    path,
                    (&mut attributes as *mut SECURITY_ATTRIBUTES).cast(),
                )
        }
    }

    pub async fn connect(path: &Path) -> io::Result<IpcStream> {
        const ATTEMPTS: usize = 20;
        const DELAY: Duration = Duration::from_millis(50);

        for attempt in 0..ATTEMPTS {
            match ClientOptions::new().open(path) {
                Ok(client) => {
                    verify_server_user(client.as_raw_handle())?;
                    return Ok(Box::new(client));
                }
                Err(err)
                    if attempt + 1 < ATTEMPTS
                        && err.raw_os_error().is_some_and(|code| {
                            matches!(code as u32, ERROR_FILE_NOT_FOUND | ERROR_PIPE_BUSY)
                        }) =>
                {
                    tokio::time::sleep(DELAY).await;
                }
                Err(err) => return Err(err),
            }
        }

        unreachable!("loop either returns a client or the last open error")
    }

    fn verify_server_user(pipe: HANDLE) -> io::Result<()> {
        let mut pid = 0;
        win32_result(unsafe { GetNamedPipeServerProcessId(pipe, &mut pid) })?;
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        let process = NonNull::new(process).ok_or_else(io::Error::last_os_error)?;
        let process = unsafe { OwnedHandle::from_raw_handle(process.as_ptr()) };
        with_user_sid(process.as_raw_handle(), |server_sid| {
            with_user_sid(unsafe { GetCurrentProcess() }, |current_sid| {
                if unsafe { EqualSid(server_sid, current_sid) } == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "IPC pipe server belongs to a different Windows user",
                    ));
                }
                Ok(())
            })
        })
    }

    fn with_user_sid<T>(
        process: HANDLE,
        use_sid: impl FnOnce(PSID) -> io::Result<T>,
    ) -> io::Result<T> {
        #[repr(C)]
        struct TokenUserBuffer {
            user: TOKEN_USER,
            sid: [u8; SECURITY_MAX_SID_SIZE as usize],
        }

        let mut token = null_mut();
        win32_result(unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) })?;
        let token = unsafe { OwnedHandle::from_raw_handle(token) };
        let mut user = MaybeUninit::<TokenUserBuffer>::uninit();
        let mut bytes_written = 0;
        win32_result(unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                user.as_mut_ptr().cast(),
                size_of::<TokenUserBuffer>() as u32,
                &mut bytes_written,
            )
        })?;
        use_sid(unsafe { (*user.as_ptr()).user.User.Sid })
    }

    fn win32_result(result: BOOL) -> io::Result<()> {
        if result == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        #[tokio::test]
        async fn named_pipe_requires_first_instance_and_accepts_same_user_on_each_instance() {
            let path = PathBuf::from(format!(r"\\.\pipe\spotuify-test-{}", uuid::Uuid::now_v7()));
            let mut listener = IpcListener::bind(&path).expect("bind first instance");
            let err = IpcListener::bind(&path)
                .err()
                .expect("reject duplicate listener");
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);

            for value in [42, 43] {
                let mut client = connect(&path).await.expect("connect as the same user");
                let mut server = listener.accept().await.expect("accept same user");
                client.write_all(&[value]).await.expect("write");
                let mut received = [0];
                server.read_exact(&mut received).await.expect("read");
                assert_eq!(received, [value]);
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn accept_admits_same_uid_peer() {
        // The peer-credential gate must not reject the common case: a
        // client running as the same user (the daemon's own uid). This
        // round-trips a byte over a same-uid connection.
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("spotuify-test.sock");
        let mut listener = IpcListener::bind(&socket).expect("bind");

        let accept = tokio::spawn(async move {
            let mut stream = listener.accept().await.expect("accept same-uid peer");
            let mut buf = [0_u8; 1];
            stream.read_exact(&mut buf).await.expect("read");
            buf[0]
        });

        let mut client = connect(&socket).await.expect("connect");
        client.write_all(&[42]).await.expect("write");
        client.flush().await.expect("flush");

        assert_eq!(accept.await.expect("join"), 42);
    }
}
