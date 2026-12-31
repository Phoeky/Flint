//! Local endpoint naming and OS access controls. Framing, deadlines and
//! connection limits belong to the shared client and server.
use super::{IpcResult, Listener, LocalIpcError, PrivateDir, Stream};
use interprocess::{
    ConnectWaitMode,
    local_socket::{GenericFilePath, ListenerOptions, ToFsName},
};
use std::{
    io,
    path::{Path, PathBuf},
};

pub(super) trait LocalTransport {
    fn validate(path: &Path) -> IpcResult<()>;
    fn address(directory: &Path) -> IpcResult<PathBuf>;
    fn private_dir(directory: &Path, desktop: bool) -> IpcResult<PrivateDir>;
    async fn listen(path: &Path) -> io::Result<Listener>;
    async fn connect(path: &Path, wait: ConnectWaitMode) -> io::Result<Stream>;
    fn release(path: &Path) -> io::Result<()>;
}

fn options(path: &Path) -> io::Result<ListenerOptions<'_>> {
    let name = path.to_fs_name::<GenericFilePath>()?;
    Ok(ListenerOptions::new().name(name).reclaim_name(false))
}

#[cfg(unix)]
pub(super) use domain_socket::DomainSocket as Platform;
#[cfg(unix)]
pub(super) use domain_socket::SocketLease;
#[cfg(windows)]
pub(super) use named_pipe::NamedPipe as Platform;

#[cfg(windows)]
mod named_pipe {
    use super::*;
    use interprocess::os::windows::{
        local_socket::ListenerOptionsExt as _,
        named_pipe::{pipe_mode::Bytes, tokio::DuplexPipeStream},
        security_descriptor::SecurityDescriptor,
    };
    use std::{fs, os::windows::ffi::OsStrExt as _, time::Duration};
    use windows_permissions::{utilities::current_process_sid, wrappers::ConvertSidToStringSid};

    pub(crate) struct NamedPipe;

    fn user_sid() -> io::Result<String> {
        let sid = current_process_sid()?;
        ConvertSidToStringSid(&sid)?
            .to_str()
            .map(str::to_owned)
            .ok_or_else(|| io::Error::other("current user SID is not Unicode"))
    }

    fn private_pipe_security_descriptor() -> io::Result<SecurityDescriptor> {
        let sid = user_sid()?;
        let sddl = format!("O:{sid}D:P(A;;GA;;;{sid})");
        let wide: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
        let sddl = widestring::U16CStr::from_slice(&wide)
            .map_err(|_| io::Error::other("invalid private pipe security descriptor"))?;
        SecurityDescriptor::deserialize(sddl)
    }

    impl NamedPipe {
        pub(crate) fn desktop_address() -> IpcResult<PathBuf> {
            Ok(format!(r"\\.\pipe\flint-desktop-v1-{}", user_sid()?).into())
        }

        pub(crate) fn desktop_store() -> IpcResult<PathBuf> {
            Ok(PathBuf::from(
                std::env::var_os("LOCALAPPDATA").ok_or(LocalIpcError::InvalidEndpoint)?,
            )
            .join("Flint"))
        }
    }

    impl LocalTransport for NamedPipe {
        fn validate(path: &Path) -> IpcResult<()> {
            let name = path
                .to_str()
                .and_then(|text| text.strip_prefix(r"\\.\pipe\"))
                .ok_or(LocalIpcError::InvalidEndpoint)?;
            if name.is_empty() || name.len() > 200 || name.contains('/') || name.contains('\0') {
                return Err(LocalIpcError::InvalidEndpoint);
            }
            Ok(())
        }

        fn address(directory: &Path) -> IpcResult<PathBuf> {
            let canonical = fs::canonicalize(directory)?;
            let mut hash = blake3::Hasher::new();
            hash.update(b"flint-history-ipc-v1");
            for unit in canonical.as_os_str().encode_wide() {
                hash.update(&unit.to_le_bytes());
            }
            let digest = hash.finalize().to_hex();
            let suffix = digest.get(..32).ok_or(LocalIpcError::Worker)?;
            Ok(format!(r"\\.\pipe\flint-history-{suffix}").into())
        }

        fn private_dir(directory: &Path, desktop: bool) -> IpcResult<PrivateDir> {
            // Retain a verified read handle without DELETE access so a
            // private CLI home can pin the desktop store against renames.
            if !desktop {
                return Ok(PrivateDir::ensure(directory)?);
            }
            match PrivateDir::open(directory) {
                Err(private_fs::Error::Io(e)) if e.kind() == io::ErrorKind::NotFound => {
                    PrivateDir::ensure(directory)?;
                    Ok(PrivateDir::open(directory)?)
                }
                opened => Ok(opened?),
            }
        }

        async fn listen(path: &Path) -> io::Result<Listener> {
            let create = || {
                options(path)?
                    .security_descriptor(private_pipe_security_descriptor()?)
                    .create_tokio()
            };
            // The linger worker may still own the previous instance. Retry
            // only exclusive creation with the same protected user DACL.
            for delay_ms in [1, 2, 4, 8, 16, 32] {
                match create() {
                    Err(e) if e.raw_os_error() == Some(5) => {
                        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    }
                    result => return result,
                }
            }
            create()
        }

        async fn connect(path: &Path, wait: ConnectWaitMode) -> io::Result<Stream> {
            // The local socket adapter ignores wait_mode on Windows. Bound
            // WaitNamedPipe itself so runtime teardown cannot wait forever.
            let pipe =
                DuplexPipeStream::<Bytes>::connect_by_path_with_wait_mode(path, wait).await?;
            Ok(Stream::NamedPipe(pipe.into()))
        }

        fn release(_: &Path) -> io::Result<()> {
            Ok(()) // The final handle releases the name.
        }
    }
}

#[cfg(unix)]
mod domain_socket {
    use super::*;
    use interprocess::local_socket::ConnectOptions;
    #[cfg(not(target_os = "macos"))]
    use interprocess::os::unix::local_socket::ListenerOptionsExt as _;
    #[cfg(target_os = "macos")]
    use std::os::unix::fs::PermissionsExt;
    use std::{
        fs,
        os::unix::fs::{FileTypeExt, MetadataExt},
    };

    // Keep one owner from before the stale probe until after unlink. The
    // directory is already verified by PrivateDir. Never unlink a lock file.
    pub(crate) struct SocketLease {
        directory: fs::File,
        bound: Option<(u64, u64)>,
    }

    impl SocketLease {
        pub(crate) fn acquire(directory: &Path) -> io::Result<Self> {
            let directory = fs::File::open(directory)?;
            directory.try_lock().map_err(|error| match error {
                fs::TryLockError::WouldBlock => io::ErrorKind::AddrInUse.into(),
                fs::TryLockError::Error(error) => error,
            })?;
            Ok(Self {
                directory,
                bound: None,
            })
        }

        fn identity(&self, path: &Path) -> io::Result<(u64, u64)> {
            let meta = fs::symlink_metadata(path)?;
            if !meta.file_type().is_socket()
                || meta.uid() != self.directory.metadata()?.uid()
                || meta.nlink() != 1
                || meta.mode() & 0o777 != 0o600
            {
                return Err(io::ErrorKind::AddrInUse.into());
            }
            Ok((meta.dev(), meta.ino()))
        }

        pub(crate) fn prepare(
            &self,
            runtime: &tokio::runtime::Runtime,
            path: &Path,
        ) -> io::Result<()> {
            let prior = match self.identity(path) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
                result => result?,
            };
            // A live older server need not hold our lock. A timeout, a full
            // backlog or an ambiguous error is never proof of an orphan.
            match runtime.block_on(super::super::with_timeout(tokio::net::UnixStream::connect(
                path,
            ))) {
                Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {}
                _ => return Err(io::ErrorKind::AddrInUse.into()),
            }
            if self.identity(path)? != prior {
                return Err(io::ErrorKind::AddrInUse.into());
            }
            fs::remove_file(path)
        }

        pub(crate) fn remember(&mut self, path: &Path) -> io::Result<()> {
            self.bound = Some(self.identity(path)?);
            Ok(())
        }

        pub(crate) fn verify(&self, path: &Path) -> io::Result<()> {
            if Some(self.identity(path)?) != self.bound {
                return Err(io::Error::other("local socket replaced"));
            }
            Ok(())
        }
    }

    impl Drop for SocketLease {
        fn drop(&mut self) {
            // Other threads can be between fork and exec with an inherited fd.
            if self.directory.unlock().is_err() {
                eprintln!("local socket directory unlock failed");
            }
        }
    }

    pub(crate) struct DomainSocket;

    impl DomainSocket {
        pub(crate) fn desktop_store() -> IpcResult<PathBuf> {
            let home = std::env::home_dir()
                .filter(|path| path.is_absolute())
                .ok_or(LocalIpcError::InvalidEndpoint)?;
            Ok(home.join(".flint"))
        }

        pub(crate) fn desktop_address() -> IpcResult<PathBuf> {
            Self::address(&Self::desktop_store()?)
        }
    }

    impl LocalTransport for DomainSocket {
        fn validate(path: &Path) -> IpcResult<()> {
            let text = path.to_str().ok_or(LocalIpcError::InvalidEndpoint)?;
            if !path.is_absolute() || text.len() >= 100 || text.as_bytes().contains(&0) {
                return Err(LocalIpcError::InvalidEndpoint);
            }
            Ok(())
        }

        fn address(directory: &Path) -> IpcResult<PathBuf> {
            Ok(directory.join("history.sock"))
        }

        fn private_dir(directory: &Path, _: bool) -> IpcResult<PrivateDir> {
            Ok(PrivateDir::ensure(directory)?)
        }

        async fn listen(path: &Path) -> io::Result<Listener> {
            // macOS rejects fchmod() on socket descriptors; set mode 0600 on
            // the bound socket path inside the already-0700 PrivateDir instead.
            #[cfg(target_os = "macos")]
            {
                let listener = options(path)?.create_tokio()?;
                if let Err(error) = fs::set_permissions(path, fs::Permissions::from_mode(0o600)) {
                    let _ = Self::release(path);
                    return Err(error);
                }
                Ok(listener)
            }
            #[cfg(not(target_os = "macos"))]
            {
                options(path)?.mode(0o600).create_tokio()
            }
        }

        async fn connect(path: &Path, wait: ConnectWaitMode) -> io::Result<Stream> {
            let name = path.to_fs_name::<GenericFilePath>()?;
            ConnectOptions::new()
                .name(name)
                .wait_mode(wait)
                .connect_tokio()
                .await
        }

        fn release(path: &Path) -> io::Result<()> {
            match fs::symlink_metadata(path) {
                Ok(meta) if meta.file_type().is_socket() => fs::remove_file(path),
                Ok(_) => Err(io::Error::other("local socket path replaced")),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e),
            }
        }
    }
}
