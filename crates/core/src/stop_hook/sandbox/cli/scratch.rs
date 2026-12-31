//! Private, per-launch Codex homes. No scanning, path-based recursive
//! deletion or TempDir fallback, even if the child or the owner fails.
use super::{History, PinnedCli};
use crate::path_guard::lock_directories;
use arcforge_platform_fs::{
    create_stage_directory, discard_open_file, input_file_identity, make_private_directory,
    open_directory_security, open_for_removal, owned_by_current_user, remove_open_item,
};
use std::{
    fs::{self, File},
    io,
    os::windows::fs::MetadataExt,
    path::Path,
    time::{Duration, Instant},
};
use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;

const CLEANUP_BUDGET: Duration = Duration::from_secs(2);

fn name(nonce: &[u8; 16]) -> String {
    format!("codex-session-{:032x}", u128::from_le_bytes(*nonce))
}

fn identity(parent: &File, home: &File, nonce: &[u8; 16]) -> io::Result<[u8; 32]> {
    let mut hash = blake3::Hasher::new_derive_key("Flint Codex private home v1");
    hash.update(nonce);
    for handle in [parent, home] {
        let (volume, id) = input_file_identity(handle)?.parts();
        hash.update(&volume.to_le_bytes());
        hash.update(&id);
        hash.update(&handle.metadata()?.creation_time().to_le_bytes());
    }
    Ok(*hash.finalize().as_bytes())
}

pub(super) fn with_home<T>(
    history: &History,
    request: &str,
    run: impl FnOnce(&Path) -> io::Result<T>,
) -> io::Result<T> {
    let root = history.cli_scratch_root()?;
    let guards = lock_directories(root)?;
    let parent = guards.last().ok_or(io::ErrorKind::InvalidInput)?;
    let mut nonce = [0; 16];
    getrandom::fill(&mut nonce).map_err(|_| io::Error::other("home ID unavailable"))?;
    let leaf = name(&nonce);
    let path = root.join(&leaf);
    let home = create_stage_directory(parent, &leaf)?;
    let registered = identity(parent, &home, &nonce).and_then(|id| {
        // The store's own ACL need not be inheritable. Restrict the new
        // directory and its future children before publishing the path.
        let security = open_directory_security(&path)?;
        if input_file_identity(&security)? != input_file_identity(&home)? {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        make_private_directory(&security)?;
        history
            .record_cli_scratch(request, &nonce, &id)
            .map_err(io::Error::other)?;
        Ok(id)
    });
    let id = match registered {
        Ok(id) => id,
        Err(error) => {
            // Exclusive creation, still empty and never given to a child.
            discard_open_file(&home)?;
            return Err(error);
        }
    };
    let outcome = run(&path);
    if identity(parent, &home, &nonce)? != id {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    remove_tree(home, &path, Instant::now() + CLEANUP_BUDGET)?;
    history
        .finish_cli_scratch(&nonce, &id, true)
        .map_err(io::Error::other)?;
    outcome
}

impl PinnedCli {
    /// Only the exclusive desktop owner calls this, before admitting turns.
    /// Keep unresolved rows for inspection or a later retry. A foreign or
    /// busy home must not prevent replay of the interrupted turn.
    pub fn recover_scratch(history: &History) -> Result<(), flint_storage::HistoryError> {
        let pending = history.pending_cli_scratch()?;
        if pending.is_empty() {
            return Ok(());
        }
        let root = history.cli_scratch_root()?;
        let guards = lock_directories(root)?;
        let parent = guards
            .last()
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        let deadline = Instant::now() + CLEANUP_BUDGET;
        for (nonce, id) in pending {
            if Instant::now() >= deadline {
                eprintln!("Codex home recovery deferred: time limit");
                break;
            }
            let result = reclaim(parent, root, &nonce, &id, deadline);
            history.finish_cli_scratch(&nonce, &id, result.is_ok())?;
            if let Err(error) = result {
                eprintln!("Codex home retained: {:?}", error.kind());
            }
        }
        Ok(())
    }
}

fn reclaim(
    parent: &File,
    root: &Path,
    nonce: &[u8; 16],
    id: &[u8; 32],
    deadline: Instant,
) -> io::Result<()> {
    let leaf = name(nonce);
    let attempt = || {
        let home = match open_for_removal(parent, &leaf, true) {
            Ok(home) => home,
            // Crash between removing the home and committing the DELETE.
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        if identity(parent, &home, nonce)? != *id {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        remove_tree(home, &root.join(&leaf), deadline)
    };
    // The execution lock can be released just before Windows finishes
    // closing the killed Job's files. Reopen and revalidate on every retry.
    let mut result = attempt();
    for delay in [5, 10, 20, 40, 80, 160].map(Duration::from_millis) {
        if !matches!(&result, Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32))
            || Instant::now() + delay >= deadline
        {
            break;
        }
        std::thread::sleep(delay);
        result = attempt();
    }
    result
}

fn remove_tree(home: File, path: &Path, deadline: Instant) -> io::Result<()> {
    let mut entries = Vec::new();
    if !owned_by_current_user(&home)? {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    collect(&home, path, 0, deadline, &mut entries)?;
    entries.push(home);
    for entry in entries {
        if Instant::now() >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        remove_open_item(&entry)?;
    }
    Ok(())
}

// Enumeration supplies single names only. Open each relative to its pinned
// parent without following reparse points, and keep every handle until the
// entire tree passes preflight. Then remove children before their parents.
fn collect(
    parent: &File,
    path: &Path,
    depth: usize,
    deadline: Instant,
    entries: &mut Vec<File>,
) -> io::Result<()> {
    for entry in fs::read_dir(path)? {
        if entries.len() + depth >= 1024 || depth >= 32 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if Instant::now() >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_str().ok_or(io::ErrorKind::InvalidData)?;
        let directory = entry.file_type()?.is_dir();
        let item = open_for_removal(parent, name, directory)?;
        if !owned_by_current_user(&item)?
            || (!directory && winapi_util::file::information(&item)?.number_of_links() != 1)
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        if directory {
            collect(&item, &entry.path(), depth + 1, deadline, entries)?;
        }
        entries.push(item);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_launch_record_prevents_spawn_and_discards_the_empty_home()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let history = History::open(temp.path())?;
        history.init_desktop()?;
        let failed = with_home(&history, "absent", |_| -> io::Result<()> {
            panic!("unregistered home reached dispatch")
        })
        .expect_err("no launch approval");
        assert!(matches!(
            failed
                .get_ref()
                .and_then(|e| e.downcast_ref::<flint_storage::HistoryError>()),
            Some(flint_storage::HistoryError::Invalid(
                "no active Codex launch"
            ))
        ));
        assert!(history.pending_cli_scratch()?.is_empty());
        for entry in fs::read_dir(temp.path())? {
            assert!(
                !entry?
                    .file_name()
                    .to_string_lossy()
                    .starts_with("codex-session-")
            );
        }
        Ok(())
    }

    #[test]
    fn recovery_requires_the_original_store_and_tolerates_an_already_removed_home() -> io::Result<()>
    {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("store");
        let other = temp.path().join("other");
        fs::create_dir(&root)?;
        fs::create_dir(&other)?;
        let guards = lock_directories(&root)?;
        let parent = guards.last().expect("store");
        let other_guards = lock_directories(&other)?;
        let foreign = other_guards.last().expect("other store");
        let nonce = [7; 16];
        let leaf = name(&nonce);
        let home = create_stage_directory(parent, &leaf)?;
        let id = identity(parent, &home, &nonce)?;
        drop(home);
        let original = root.join(&leaf);
        let moved = other.join(&leaf);
        fs::write(original.join("partial"), b"local")?;
        fs::rename(&original, &moved)?;
        let deadline = Instant::now() + CLEANUP_BUDGET;
        assert_eq!(
            reclaim(foreign, &other, &nonce, &id, deadline)
                .expect_err("wrong parent")
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        fs::rename(&moved, &original)?;
        assert_eq!(
            reclaim(parent, &root, &nonce, &id, Instant::now())
                .expect_err("expired")
                .kind(),
            io::ErrorKind::TimedOut
        );
        assert_eq!(fs::read(original.join("partial"))?, b"local");
        reclaim(parent, &root, &nonce, &id, deadline)?;
        assert!(!original.try_exists()?);
        reclaim(parent, &root, &nonce, &id, deadline)?;
        Ok(())
    }
}
