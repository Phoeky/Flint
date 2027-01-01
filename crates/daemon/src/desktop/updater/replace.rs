//! A copy of the old daemon runs only the replacement entry point. It derives
//! the install root from its own image, never from IPC, the registry or a ZIP.
use super::{
    CURRENT, INVALID, Stage, Version,
    package::{self, HELPER, PAYLOAD, PREFIX},
};
use private_fs::PrivateDir;
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    os::windows::{fs::MetadataExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
use winreg::{
    RegKey,
    enums::{HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, KEY_WOW64_64KEY},
};

const ARP: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\Flint";
const CLEANUP: &str = "FLINT_COMPLETED_UPDATE";

#[cfg(test)]
mod tests;

fn invalid() -> io::Error {
    io::Error::other(INVALID)
}

// Pin the exact processes before acknowledging the restart. Process IDs alone
// can be reused while the desktop and its daemon release their images.
#[allow(unsafe_code)]
mod process {
    use super::*;
    use std::os::windows::{
        ffi::OsStringExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    };
    use windows_sys::Win32::{
        Foundation::WAIT_OBJECT_0,
        System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
            PROCESS_SYNCHRONIZE, QueryFullProcessImageNameW, WaitForSingleObject,
        },
    };

    pub(super) fn pin(pid: u32, expected: &Path) -> io::Result<OwnedHandle> {
        // SAFETY: OpenProcess takes only values. Transfer its non-null owned
        // result once and keep it alive for the entire image query.
        let handle = unsafe {
            let raw = OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                0,
                pid,
            );
            if raw.is_null() {
                return Err(io::Error::last_os_error());
            }
            OwnedHandle::from_raw_handle(raw)
        };
        let mut path = vec![0u16; 32768];
        let mut len = path.len() as u32;
        // SAFETY: len is the capacity in UTF-16 units, both outputs are live.
        if unsafe {
            QueryFullProcessImageNameW(handle.as_raw_handle(), 0, path.as_mut_ptr(), &mut len)
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let path = std::ffi::OsString::from_wide(&path[..len as usize]);
        if dunce::canonicalize(path)? != dunce::canonicalize(expected)? {
            return Err(invalid());
        }
        Ok(handle)
    }
    pub(super) fn wait(handle: &OwnedHandle, expected: u32) -> io::Result<()> {
        let mut code = 1;
        // SAFETY: the process handle remains owned while waiting and code is a
        // writable DWORD. A timeout or abnormal exit never authorizes a swap.
        unsafe {
            if WaitForSingleObject(handle.as_raw_handle(), 30000) != WAIT_OBJECT_0
                || GetExitCodeProcess(handle.as_raw_handle(), &mut code) == 0
                || code != expected
            {
                return Err(invalid());
            }
        }
        Ok(())
    }
}

fn stage_name(name: &str) -> bool {
    name.strip_prefix(PREFIX)
        .is_some_and(|s| s.len() == 32 && s.bytes().all(|c| c.is_ascii_hexdigit()))
}

pub(super) fn launch(stage: &mut Stage, pid: u32, cancelled: impl Fn() -> bool) -> io::Result<()> {
    let root = package::root()?;
    if stage.path.parent() != Some(&root) {
        return Err(invalid());
    }
    process::pin(pid, &root.join("flint.exe"))?;
    handoff(&stage.path, pid, &stage.version, stage.inventory, cancelled)?;
    stage.handed_off = true;
    Ok(())
}

fn handoff(
    stage: &Path,
    pid: u32,
    version: &str,
    inventory: [u8; 32],
    cancelled: impl Fn() -> bool,
) -> io::Result<()> {
    let root = package::root()?;
    let helper = stage.join(HELPER);
    if helper.try_exists()? {
        fs::remove_file(&helper)?
    }
    let private = PrivateDir::open(stage).map_err(io::Error::other)?;
    io::copy(
        &mut File::open(std::env::current_exe()?)?,
        &mut private.create(HELPER).map_err(io::Error::other)?,
    )?;
    let ack = stage.join("waiting");
    if ack.try_exists()? {
        fs::remove_file(&ack)?
    }
    let mut child = Command::new(&helper)
        .arg("apply-update")
        .current_dir(&root)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()?;
    let mut handshake = || -> io::Result<()> {
        let mut input = child.stdin.take().ok_or_else(invalid)?;
        writeln!(
            input,
            "{} {} {} {}",
            std::process::id(),
            pid,
            version,
            hex::encode(inventory)
        )?;
        drop(input);
        let start = Instant::now();
        loop {
            if cancelled()
                || start.elapsed() > Duration::from_secs(2)
                || child.try_wait()?.is_some()
            {
                return Err(invalid());
            }
            if ack.is_file() {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(15));
        }
    };
    if let Err(error) = handshake() {
        if child.try_wait()?.is_none() {
            child.kill()?;
            child.wait()?;
        }
        return Err(error);
    }
    // The helper deliberately outlives both parents after this point.
    Ok(())
}

fn registration(root: &Path, key: &str) -> io::Result<Option<RegKey>> {
    let key = match RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey_with_flags(key, KEY_QUERY_VALUE | KEY_SET_VALUE | KEY_WOW64_64KEY)
    {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    let location: String = key.get_value("InstallLocation")?;
    if dunce::canonicalize(location).is_ok_and(|location| location == root) {
        Ok(Some(key))
    } else {
        Ok(None)
    }
}

fn plain(path: &Path, directory: bool) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Ok(m)
            if m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
                || m.is_dir() != directory =>
        {
            Err(invalid())
        }
        result => result.map(|_| true),
    }
}

const MANAGED: &str = "UpdatedFiles";

fn managed_value(reg: &RegKey) -> io::Result<Option<String>> {
    match reg.get_value(MANAGED) {
        Ok(value) => Ok(Some(value)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn managed_files(value: Option<&str>) -> io::Result<package::Inventory> {
    let value = value.unwrap_or("{}");
    if value.len() > 4 * 1024 * 1024 {
        return Err(invalid());
    }
    Ok(serde_json::from_str(value)?)
}

// NSIS keeps its original compile-time removal list. Only the matching HKCU
// installation can own additional files, and user edits must survive uninstall.
fn remove_managed(root: &Path, reg: &RegKey) -> io::Result<()> {
    let mut dirs = std::collections::BTreeSet::new();
    for (name, expected) in managed_files(managed_value(reg)?.as_deref())? {
        check_parents(root, &name)?;
        let path = root.join(&name);
        if !plain(&path, false)? {
            continue;
        }
        if file_hash(&path)? == expected {
            fs::remove_file(path)?;
            for (offset, _) in name.match_indices('/') {
                dirs.insert(root.join(&name[..offset]));
            }
        }
    }
    for dir in dirs.iter().rev() {
        if let Err(e) = fs::remove_dir(dir)
            && e.kind() != io::ErrorKind::DirectoryNotEmpty
        {
            return Err(e);
        }
    }
    reg.delete_value(MANAGED)
}

fn file_hash(path: &Path) -> io::Result<[u8; 32]> {
    package::stream(
        File::open(path)?,
        io::sink(),
        1024 * 1024 * 1024,
        &Default::default(),
    )
}

pub fn uninstall_updates() -> io::Result<()> {
    let root = package::root()?;
    let reg = registration(&root, ARP)?.ok_or_else(invalid)?;
    if managed_value(&reg)?.is_some() {
        remove_managed(&root, &reg)?;
    }
    Ok(())
}

#[allow(unsafe_code)]
fn move_new(source: &Path, target: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::MoveFileW;
    let wide = |path: &Path| {
        path.as_os_str()
            .encode_wide()
            .chain([0])
            .collect::<Vec<_>>()
    };
    let from = wide(source);
    let to = wide(target);
    // SAFETY: both nul-terminated buffers remain live for the synchronous call.
    if unsafe { MoveFileW(from.as_ptr(), to.as_ptr()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

// The private journal precedes the first rename. A missing payload entry
// means its rename happened, even if the process died immediately afterwards.
const JOURNAL: &str = "rollback.json";

#[derive(serde::Serialize, serde::Deserialize)]
struct Journal {
    previous: Option<String>,
    managed: Option<String>,
    dirs: std::collections::BTreeSet<String>,
    files: Vec<String>,
    created: std::collections::BTreeMap<String, [u8; 32]>,
}

fn check_parents(root: &Path, name: &str) -> io::Result<()> {
    if !package::allowed(name) {
        return Err(invalid());
    }
    let mut parent = root.to_owned();
    if let Some((dirs, _)) = name.rsplit_once('/') {
        for dir in dirs.split('/') {
            parent.push(dir);
            plain(&parent, true)?;
        }
    }
    Ok(())
}

impl Journal {
    fn prepare(
        root: &Path,
        stage: &Path,
        files: &package::Inventory,
        previous: Option<String>,
        managed: Option<String>,
    ) -> io::Result<Self> {
        let private = PrivateDir::open(stage).map_err(io::Error::other)?;
        let mut journal = Self {
            previous,
            managed,
            dirs: Default::default(),
            files: Vec::new(),
            created: Default::default(),
        };
        for (name, hash) in files {
            check_parents(root, name)?;
            for (offset, _) in name.match_indices('/') {
                let dir = &name[..offset];
                if !plain(&root.join(dir), true)? {
                    journal.dirs.insert(dir.into());
                }
            }
            if !plain(&root.join(name), false)? {
                journal.created.insert(name.clone(), *hash);
            }
            journal.files.push(name.clone());
        }
        private.create_dir("backup").map_err(io::Error::other)?;
        private
            .write_atomic(JOURNAL, &serde_json::to_vec(&journal)?)
            .map_err(io::Error::other)?;
        Ok(journal)
    }

    fn install(&self, root: &Path, stage: &Path, index: usize) -> io::Result<()> {
        let name = &self.files[index];
        check_parents(root, name)?;
        let target = root.join(name);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        let source = stage.join(PAYLOAD).join(name);
        if self.created.contains_key(name) {
            // A file created by the user after preflight must never be overwritten.
            move_new(&source, &target)?;
        } else {
            if !plain(&target, false)? {
                return Err(invalid());
            }
            fs::hard_link(&target, stage.join("backup").join(index.to_string()))?;
            fs::rename(source, target)?;
        }
        Ok(())
    }

    fn rollback(&self, root: &Path, stage: &Path, key: &str) -> io::Result<()> {
        let backup = stage.join("backup");
        let payload = stage.join(PAYLOAD);
        if !plain(&backup, true)? || !plain(&payload, true)? {
            return Err(invalid());
        }
        for (index, name) in self.files.iter().enumerate().rev() {
            check_parents(root, name)?;
            check_parents(&payload, name)?;
            let target = root.join(name);
            let old = backup.join(index.to_string());
            if plain(&payload.join(name), false)? {
                continue;
            }
            if plain(&old, false)? {
                plain(&target, false)?;
                fs::rename(old, target)?;
            } else if let Some(expected) = self.created.get(name)
                && plain(&target, false)?
                && file_hash(&target)? == *expected
            {
                fs::remove_file(target)?;
            }
        }
        for dir in self.dirs.iter().rev() {
            let prefix = format!("{dir}/");
            if !self.files.iter().any(|name| name.starts_with(&prefix)) {
                return Err(invalid());
            }
            if plain(&root.join(dir), true)?
                && let Err(e) = fs::remove_dir(root.join(dir))
                && e.kind() != io::ErrorKind::DirectoryNotEmpty
            {
                return Err(e);
            }
        }
        if let Some(previous) = &self.previous
            && let Some(reg) = registration(root, key)?
        {
            reg.set_value("DisplayVersion", previous)?;
            if let Some(managed) = &self.managed {
                reg.set_value(MANAGED, managed)?;
            } else if let Err(e) = reg.delete_value(MANAGED)
                && e.kind() != io::ErrorKind::NotFound
            {
                return Err(e);
            }
        }
        Ok(())
    }
}

fn replace(
    root: &Path,
    stage: &Path,
    inventory: [u8; 32],
    version: &str,
    key: &str,
    start: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let private = PrivateDir::open(stage).map_err(io::Error::other)?;
    let files = package::verified_inventory(&private, inventory)?;
    let reg = registration(root, key)?;
    let previous = reg
        .as_ref()
        .map(|key| key.get_value("DisplayVersion"))
        .transpose()?;
    let managed = reg.as_ref().map(managed_value).transpose()?.flatten();
    let journal = Journal::prepare(root, stage, &files, previous, managed)?;
    let result = (|| {
        for index in 0..journal.files.len() {
            journal.install(root, stage, index)?;
        }
        if let Some(key) = &reg {
            let mut tracked = managed_files(journal.managed.as_deref())?;
            for (name, hash) in &files {
                if journal.created.contains_key(name) || tracked.contains_key(name) {
                    tracked.insert(name.clone(), *hash);
                }
            }
            key.set_value(MANAGED, &serde_json::to_string(&tracked)?)?;
            key.set_value("DisplayVersion", &version)?;
        }
        start()
    })();
    if result.is_err() {
        journal.rollback(root, stage, key)?;
    }
    fs::remove_file(stage.join(JOURNAL))?;
    fs::remove_dir_all(stage.join("backup"))?;
    result
}

fn restart(root: &Path, name: &str) -> io::Result<()> {
    let mut desktop = Command::new(root.join("flint.exe"))
        .current_dir(root)
        .env(CLEANUP, name)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    for _ in 0..10 {
        thread::sleep(Duration::from_millis(100));
        if desktop.try_wait()?.is_some() {
            return Err(io::Error::other("desktop exited during startup"));
        }
    }
    Ok(())
}

fn journal_bytes(dir: &PrivateDir) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    dir.open_file(JOURNAL)
        .map_err(io::Error::other)?
        .take(12 * 1024 * 1024)
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn restore(root: &Path, stage: &Path, hash: [u8; 32], key: &str) -> io::Result<()> {
    let dir = PrivateDir::open(stage).map_err(io::Error::other)?;
    let bytes = journal_bytes(&dir)?;
    if package::digest(&bytes) != hash {
        return Err(invalid());
    }
    let journal: Journal = serde_json::from_slice(&bytes)?;
    journal.rollback(root, stage, key)?;
    fs::remove_file(stage.join(JOURNAL))?;
    fs::remove_dir_all(stage.join("backup"))
}

// The runner checks for interrupted swaps before starting Flutter. Acquire an
// exclusive lease only after both the previous daemon and its helper are gone.
fn pending(root: &Path) -> io::Result<Option<(PathBuf, [u8; 32], File)>> {
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str().filter(|n| stage_name(n)) else {
            continue;
        };
        let path = entry.path();
        if !plain(&path, true)? {
            continue;
        }
        let interrupted = path.join(JOURNAL).try_exists()?;
        let Ok(dir) = PrivateDir::open(&path) else {
            if interrupted {
                return Err(invalid());
            }
            continue;
        };
        let Ok(mut owner) = dir.open_file(package::OWNER) else {
            if interrupted {
                return Err(invalid());
            }
            continue;
        };
        use std::os::windows::io::AsHandle;
        let lock = File::from(owner.as_handle().try_clone_to_owned()?);
        match lock.try_lock() {
            Ok(()) => (),
            Err(fs::TryLockError::WouldBlock)
                if interrupted || path.join("waiting").try_exists()? =>
            {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            Err(fs::TryLockError::WouldBlock) => continue,
            Err(fs::TryLockError::Error(error)) => return Err(error),
        }
        let mut marker = Vec::new();
        (&mut owner).take(64).read_to_end(&mut marker)?;
        if marker != name.as_bytes() {
            if interrupted {
                return Err(invalid());
            }
            continue;
        }
        if path.join(JOURNAL).try_exists()? {
            let bytes = journal_bytes(&dir)?;
            let _: Journal = serde_json::from_slice(&bytes)?;
            return Ok(Some((path, package::digest(&bytes), lock)));
        }
        if !path.join("backup").try_exists()? && !path.join("waiting").try_exists()? {
            drop(dir);
            drop(owner);
            fs::remove_dir_all(path)?;
        }
    }
    Ok(None)
}

pub fn recover_update(pid: u32) -> io::Result<bool> {
    let root = package::root()?;
    process::pin(pid, &root.join("flint.exe"))?;
    let Some((stage, hash, lock)) = pending(&root)? else {
        return Ok(false);
    };
    // Downgrade to a shared lease while the runner owns the instance mutex.
    lock.unlock()?;
    let _lease = package::lease(&stage)?;
    handoff(&stage, pid, "rollback", hash, || false)?;
    Ok(true)
}

pub fn run_updater() -> io::Result<()> {
    let exe = dunce::canonicalize(std::env::current_exe()?)?;
    let stage = exe.parent().ok_or_else(invalid)?;
    let name = stage
        .file_name()
        .and_then(|v| v.to_str())
        .filter(|n| stage_name(n))
        .ok_or_else(invalid)?;
    let root = stage.parent().ok_or_else(invalid)?;
    if exe.file_name().is_none_or(|s| s != HELPER) {
        return Err(invalid());
    }
    let dir = PrivateDir::open(stage).map_err(io::Error::other)?;
    let _lease = package::lease(stage)?;
    let mut value = String::new();
    io::stdin().take(256).read_to_string(&mut value)?;
    let fields: Vec<_> = value.split_whitespace().collect();
    let [server, pid, version, hash] = fields.as_slice() else {
        return Err(invalid());
    };
    if *version != "rollback" {
        let current = Version::parse(CURRENT).map_err(|_| invalid())?;
        if !Version::parse(version)
            .map_err(|_| invalid())?
            .cmp_precedence(&current)
            .is_gt()
        {
            return Err(invalid());
        }
    }
    let mut inventory = [0; 32];
    hex::decode_to_slice(hash, &mut inventory).map_err(|_| invalid())?;
    let daemon = process::pin(
        server.parse().map_err(|_| invalid())?,
        &root.join("flint-daemon.exe"),
    )?;
    let desktop = process::pin(pid.parse().map_err(|_| invalid())?, &root.join("flint.exe"))?;
    dir.create("waiting").map_err(io::Error::other)?;
    process::wait(&daemon, if *version == "rollback" { 10 } else { 0 })?;
    process::wait(&desktop, 0)?;
    if *version == "rollback" {
        restore(root, stage, inventory, ARP)?;
        return restart(root, name);
    }
    if let Err(error) = replace(root, stage, inventory, version, ARP, || restart(root, name)) {
        // A remaining backup means rollback itself failed. Preserve it for recovery.
        if !stage.join("backup").try_exists()? {
            restart(root, name)?;
        }
        return Err(error);
    }
    Ok(())
}

// The helper image is locked until it exits. Only the relaunched desktop's
// bundled daemon inherits the exact nonce. Never sweep other staged updates.
pub fn cleanup_updater() {
    let Ok(name) = std::env::var(CLEANUP) else {
        return;
    };
    let Ok(root) = package::root() else { return };
    let stage = root.join(&name);
    if !stage_name(&name) || PrivateDir::open(&stage).is_err() || !stage.join("waiting").is_file() {
        return;
    }
    for _ in 0..80 {
        if !stage.join("backup").exists() && fs::remove_file(stage.join(HELPER)).is_ok() {
            if fs::remove_dir_all(&stage).is_err() {
                eprintln!("Unable to remove update staging directory");
            }
            return;
        }
        thread::sleep(Duration::from_millis(40));
    }
    eprintln!("Update helper still in use");
}
