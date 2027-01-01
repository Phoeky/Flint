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
    pub(super) fn wait(handle: &OwnedHandle) -> io::Result<()> {
        let mut code = 1;
        // SAFETY: the process handle remains owned while waiting and code is a
        // writable DWORD. A timeout or abnormal exit never authorizes a swap.
        unsafe {
            if WaitForSingleObject(handle.as_raw_handle(), 30000) != WAIT_OBJECT_0
                || GetExitCodeProcess(handle.as_raw_handle(), &mut code) == 0
                || code != 0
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
    let helper = stage.path.join(HELPER);
    if stage.path.parent() != Some(&root) {
        return Err(invalid());
    }
    process::pin(pid, &root.join("flint.exe"))?;
    if helper.try_exists()? {
        fs::remove_file(&helper)?
    }
    io::copy(
        &mut File::open(std::env::current_exe()?)?,
        &mut stage.create(HELPER)?,
    )?;
    let ack = stage.path.join("waiting");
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
            stage.version,
            hex::encode(stage.inventory)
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
    stage.handed_off = true;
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

#[derive(Default)]
struct Changes {
    files: Vec<(PathBuf, Option<PathBuf>)>,
    dirs: Vec<PathBuf>,
}

impl Changes {
    fn install(&mut self, root: &Path, stage: &Path, name: &str) -> io::Result<()> {
        let mut dir = root.to_owned();
        if let Some((parent, _)) = name.rsplit_once('/') {
            for part in parent.split('/') {
                dir.push(part);
                if !plain(&dir, true)? {
                    fs::create_dir(&dir)?;
                    self.dirs.push(dir.clone());
                }
            }
        }
        let target = root.join(name);
        let backup = if plain(&target, false)? {
            let backup = stage.join("backup").join(self.files.len().to_string());
            fs::hard_link(&target, &backup)?;
            Some(backup)
        } else {
            None
        };
        // Same-volume rename replaces the directory entry atomically. The
        // backup still references the original file, including its ACL.
        fs::rename(stage.join(PAYLOAD).join(name), &target)?;
        self.files.push((target, backup));
        Ok(())
    }

    fn rollback(self) -> io::Result<()> {
        let mut result = Ok(());
        for (target, backup) in self.files.into_iter().rev() {
            result = result.and(match backup {
                Some(old) => fs::rename(old, target),
                None => fs::remove_file(target),
            });
        }
        for path in self.dirs.into_iter().rev() {
            result = result.and(fs::remove_dir(path));
        }
        result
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
    let previous: Option<String> = reg
        .as_ref()
        .map(|key| key.get_value("DisplayVersion"))
        .transpose()?;
    private.create_dir("backup").map_err(io::Error::other)?;
    let mut changes = Changes::default();
    let mut version_changed = false;
    let result = (|| {
        for name in files.keys() {
            changes.install(root, stage, name)?;
        }
        if let Some(key) = &reg {
            key.set_value("DisplayVersion", &version)?;
            version_changed = true;
        }
        start()
    })();
    if result.is_err() {
        let rollback = changes.rollback();
        if version_changed && let (Some(key), Some(previous)) = (reg, previous) {
            key.set_value("DisplayVersion", &previous)?;
        }
        rollback?;
    }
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
    let mut value = String::new();
    io::stdin().take(256).read_to_string(&mut value)?;
    let fields: Vec<_> = value.split_whitespace().collect();
    let [server, pid, version, hash] = fields.as_slice() else {
        return Err(invalid());
    };
    let current = Version::parse(CURRENT).map_err(|_| invalid())?;
    if !Version::parse(version)
        .map_err(|_| invalid())?
        .cmp_precedence(&current)
        .is_gt()
    {
        return Err(invalid());
    }
    let mut inventory = [0; 32];
    hex::decode_to_slice(hash, &mut inventory).map_err(|_| invalid())?;
    let daemon = process::pin(
        server.parse().map_err(|_| invalid())?,
        &root.join("flint-daemon.exe"),
    )?;
    let desktop = process::pin(pid.parse().map_err(|_| invalid())?, &root.join("flint.exe"))?;
    dir.create("waiting").map_err(io::Error::other)?;
    process::wait(&daemon)?;
    process::wait(&desktop)?;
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
