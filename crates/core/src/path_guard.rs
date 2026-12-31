//! Short-lived guards for canonical paths. Keep the returned handles alive through the
//! operation, not while waiting for approval. Reacquire and revalidate on every reply.
use same_file::Handle;
use std::{
    fs::{File, OpenOptions},
    io,
    path::Path,
};

#[cfg(windows)]
use {
    std::os::windows::fs::{MetadataExt, OpenOptionsExt},
    windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ, FILE_SHARE_READ, FILE_SHARE_WRITE,
    },
};

#[cfg(windows)]
pub fn lock_directories(path: &Path) -> io::Result<Vec<File>> {
    let components: Vec<_> = path.ancestors().take(257).collect();
    if !path.is_absolute() || components.len() > 256 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    // Walk from the volume down. Do not follow a replacement junction or share delete
    // access: each already-opened directory stays in place while opening its child.
    let mut locks = Vec::with_capacity(components.len());
    for part in components.into_iter().rev() {
        let file = File::options()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(part)?;
        let meta = file.metadata()?;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 || !meta.is_dir() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        locks.push(file);
    }
    Ok(locks)
}

#[cfg(not(windows))]
pub fn lock_directories(path: &Path) -> io::Result<Vec<File>> {
    // Portable fallback checks resolution only; it does not provide Windows share locks.
    if std::fs::canonicalize(path)? != path {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(Vec::new())
}

pub(crate) fn lock_parent(path: &Path) -> io::Result<Vec<File>> {
    lock_directories(path.parent().ok_or(io::ErrorKind::InvalidInput)?)
}

/// Retain identities across a human decision without preventing a rename
/// during the wait. Take short-lived share locks before using either path.
pub struct GitRootIdentity {
    path: std::path::PathBuf,
    root: Handle,
    marker: Handle,
    linked: bool,
}

impl GitRootIdentity {
    pub fn repository(path: &Path) -> io::Result<Self> {
        Self::pin(path, false)
    }

    pub fn checkout(path: &Path) -> io::Result<Self> {
        Self::pin(path, true)
    }

    fn pin(path: &Path, linked: bool) -> io::Result<Self> {
        let _locks = Self::guards(path, linked)?;
        Ok(Self {
            path: path.to_owned(),
            root: Handle::from_path(path)?,
            marker: Handle::from_path(path.join(".git"))?,
            linked,
        })
    }

    fn guards(path: &Path, linked: bool) -> io::Result<Vec<File>> {
        let marker = path.join(".git");
        if !linked {
            return lock_directories(&marker);
        }
        let mut locks = lock_directories(path)?;
        locks.push(open_regular(File::options().read(true), &marker)?);
        Ok(locks)
    }

    pub fn lock(&self) -> io::Result<Vec<File>> {
        let locks = Self::guards(&self.path, self.linked)?;
        if Handle::from_path(&self.path)? != self.root
            || Handle::from_path(self.path.join(".git"))? != self.marker
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(locks)
    }
}

pub(crate) fn open_regular(options: &mut OpenOptions, path: &Path) -> io::Result<File> {
    #[cfg(windows)]
    options
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    regular_file(options.open(path)?)
}

/// Acquire deletion rights without scheduling deletion. Closing on an audit error,
/// cancellation or a stale identity must leave the file intact. No other reader
/// may keep a shared data handle alive past our final disposition and close.
#[cfg(windows)]
pub(crate) fn open_for_delete(path: &Path) -> io::Result<File> {
    regular_file(
        File::options()
            .access_mode(FILE_GENERIC_READ | DELETE)
            .share_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?,
    )
}

fn regular_file(file: File) -> io::Result<File> {
    let meta = file.metadata()?;
    #[cfg(windows)]
    if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    if !meta.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(file)
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn directory_and_file_guards_exclude_replacement_only_while_held() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let parent = fs::canonicalize(temp.path())?.join("parent");
        let nested = parent.join("nested");
        fs::create_dir_all(&nested)?;
        let leaf = nested.join("fixture.txt");
        fs::write(&leaf, b"before")?;
        let dirs = lock_parent(&leaf)?;
        assert!(fs::rename(&parent, parent.with_extension("moved")).is_err());
        assert!(fs::rename(&nested, nested.with_extension("moved")).is_err());
        let file = open_regular(File::options().read(true), &leaf)?;
        assert!(fs::rename(&leaf, leaf.with_extension("moved")).is_err());
        assert!(fs::write(&leaf, b"changed").is_err());
        assert_eq!(fs::read(&leaf)?, b"before");
        drop(file);
        fs::rename(&leaf, leaf.with_extension("moved"))?;
        drop(dirs);
        fs::rename(&nested, nested.with_extension("moved"))?;
        fs::rename(&parent, parent.with_extension("moved"))?;
        Ok(())
    }
}
