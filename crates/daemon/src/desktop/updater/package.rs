use super::{
    DISK, INVALID, NativeToolCancellationToken, Outcome,
    releases::{SUMS, bundle},
};
use aws_lc_rs::digest::{Context, SHA256};
use private_fs::{PrivateDir, PrivateFile};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, BufReader, Read, Seek, Write},
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};
use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;

pub(super) const PREFIX: &str = ".flint-update-";
pub(super) const HELPER: &str = "flint-updater.exe";
pub(super) const PAYLOAD: &str = "payload";
pub(super) const OWNER: &str = "owner.lock";
pub(super) const REQUIRED: &[&str] = &[
    "flint.exe",
    "flint-daemon.exe",
    "bin/flint.exe",
    "flint_pipe.dll",
    "flutter_windows.dll",
    "data/app.so",
    "data/icudtl.dat",
    "data/flutter_assets/AssetManifest.bin",
];
const MAX_EXPANDED: u64 = 1024 * 1024 * 1024;
pub(super) type Inventory = BTreeMap<String, [u8; 32]>;

pub(super) struct Stage {
    pub path: PathBuf,
    pub version: String,
    pub inventory: [u8; 32],
    pub handed_off: bool,
    expected: Option<[u8; 32]>,
    _lease: File,
}

impl Drop for Stage {
    fn drop(&mut self) {
        if !self.handed_off && fs::remove_dir_all(&self.path).is_err() {
            eprintln!("Unable to remove temporary update files");
        }
    }
}

pub(super) fn root() -> io::Result<PathBuf> {
    let exe = dunce::canonicalize(std::env::current_exe()?)?;
    if exe
        .file_name()
        .is_none_or(|s| !s.eq_ignore_ascii_case("flint-daemon.exe"))
    {
        return Err(io::Error::other(INVALID));
    }
    exe.parent()
        .map(Path::to_owned)
        .ok_or_else(|| io::Error::other(INVALID))
}

impl Stage {
    pub fn new(store: &Path) -> io::Result<Self> {
        let root = root()?;
        if crate::worktree::overlaps(&root, store) || !root.join("flint.exe").is_file() {
            return Err(io::Error::other(INVALID));
        }
        Self::at(&root)
    }

    pub fn at(root: &Path) -> io::Result<Self> {
        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce).map_err(io::Error::other)?;
        let path = root.join(format!("{PREFIX}{}", hex::encode(nonce)));
        if path.try_exists()? {
            return Err(io::Error::other(INVALID));
        }
        let dir = PrivateDir::ensure(&path).map_err(io::Error::other)?;
        let mut owner = dir.create(OWNER).map_err(io::Error::other)?;
        owner.write_all(
            path.file_name()
                .ok_or_else(|| io::Error::other(INVALID))?
                .as_encoded_bytes(),
        )?;
        let lease = lease(&path)?;
        Ok(Self {
            _lease: lease,
            path,
            version: String::new(),
            inventory: [0; 32],
            handed_off: false,
            expected: None,
        })
    }

    pub fn create(&self, name: &str) -> io::Result<PrivateFile> {
        PrivateDir::open(&self.path)
            .and_then(|dir| dir.create(name))
            .map_err(io::Error::other)
    }

    // Pin the digest from the HTTPS response in memory. The staged copy of
    // SHA256SUMS is never an authority for the subsequent ZIP verification.
    pub fn save_checksums(&mut self, name: &str, bytes: &[u8]) -> Outcome<()> {
        let expected = checksum(bytes, name)?;
        self.create(SUMS)
            .and_then(|mut f| f.write_all(bytes))
            .map_err(|_| DISK)?;
        self.expected = Some(expected);
        Ok(())
    }

    pub fn prepare(mut self, version: &str, stop: &NativeToolCancellationToken) -> Outcome<Self> {
        let dir = PrivateDir::open(&self.path).map_err(|_| DISK)?;
        let name = format!("{}.zip", bundle(version));
        let expected = self.expected.take().ok_or(INVALID)?;
        // Hold the same read-only image from hashing through extraction.
        let file = File::options()
            .read(true)
            .share_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(self.path.join(&name))
            .map_err(|_| DISK)?;
        private_fs::verify(&file).map_err(|_| INVALID)?;
        let mut archive = BufReader::with_capacity(256 * 1024, file);
        if stream(&mut archive, io::sink(), 512 * 1024 * 1024, stop).map_err(|_| INVALID)?
            != expected
        {
            return Err(INVALID);
        }
        archive.rewind().map_err(|_| DISK)?;
        let payload = dir.create_dir(PAYLOAD).map_err(|_| DISK)?;
        let inventory = extract(archive, version, &payload, stop)?;
        let bytes = serde_json::to_vec(&inventory).map_err(|_| INVALID)?;
        self.inventory = digest(&bytes);
        self.create("inventory.json")
            .and_then(|mut f| f.write_all(&bytes))
            .map_err(|_| DISK)?;
        self.version = version.to_owned();
        Ok(self)
    }
}

pub(super) fn lease(stage: &Path) -> io::Result<File> {
    let file = File::options()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(stage.join(OWNER))?;
    private_fs::verify(&file).map_err(io::Error::other)?;
    file.try_lock_shared()?;
    Ok(file)
}

pub(super) fn digest(bytes: &[u8]) -> [u8; 32] {
    let mut result = [0; 32];
    result.copy_from_slice(aws_lc_rs::digest::digest(&SHA256, bytes).as_ref());
    result
}

pub(super) fn checksum(bytes: &[u8], name: &str) -> Outcome<[u8; 32]> {
    let mut found = None;
    for line in std::str::from_utf8(bytes).map_err(|_| INVALID)?.lines() {
        let (hash, file) = line.split_once("  ").ok_or(INVALID)?;
        if file == name {
            if found.is_some() {
                return Err(INVALID);
            }
            let mut value = [0; 32];
            hex::decode_to_slice(hash, &mut value).map_err(|_| INVALID)?;
            found = Some(value);
        }
    }
    found.ok_or(INVALID)
}

pub(super) fn stream(
    mut input: impl Read,
    mut output: impl Write,
    mut remaining: u64,
    stop: &NativeToolCancellationToken,
) -> io::Result<[u8; 32]> {
    let mut hash = Context::new(&SHA256);
    let mut buf = vec![0; 128 * 1024];
    loop {
        if stop.is_cancelled() {
            return Err(io::Error::other("cancelled"));
        }
        let n = input.read(&mut buf)?;
        if n == 0 {
            break;
        }
        remaining = remaining
            .checked_sub(n as u64)
            .ok_or_else(|| io::Error::other(INVALID))?;
        hash.update(&buf[..n]);
        output.write_all(&buf[..n])?;
    }
    let mut result = [0; 32];
    result.copy_from_slice(hash.finish().as_ref());
    Ok(result)
}

fn safe_component(s: &str) -> bool {
    let stem = s.split('.').next().unwrap_or_default().to_ascii_uppercase();
    !s.is_empty()
        && !s.ends_with([' ', '.'])
        && s.len() <= 200
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" ._-+@".contains(&b))
        && !matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        && !(stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.as_bytes()[3].is_ascii_digit())
}

pub(super) fn allowed(file: &str) -> bool {
    file.len() <= 512
        && file.split('/').all(safe_component)
        && (REQUIRED.contains(&file)
            || file.starts_with("data/flutter_assets/")
            || matches!(
                file,
                "native_assets.json" | "LICENSE" | "README.md" | "SECURITY.md"
            )
            || (!file.contains('/') && file.ends_with(".dll")))
}

fn extract(
    archive: impl Read + Seek,
    version: &str,
    payload: &PrivateDir,
    stop: &NativeToolCancellationToken,
) -> Outcome<Inventory> {
    let mut zip = zip::ZipArchive::new(archive).map_err(|_| INVALID)?;
    if zip.len() > 4096 || zip.has_duplicate_names() {
        return Err(INVALID);
    }
    let prefix = format!("{}/", bundle(version));
    let mut remaining = MAX_EXPANDED;
    let mut inventory = Inventory::new();
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).map_err(|_| INVALID)?;
        let raw = std::str::from_utf8(entry.name_raw()).map_err(|_| INVALID)?;
        let name = raw.strip_prefix(&prefix).ok_or(INVALID)?.to_owned();
        if entry.is_symlink() || entry.enclosed_name().is_none() {
            return Err(INVALID);
        }
        if entry.is_dir() {
            if !name.is_empty()
                && !name
                    .strip_suffix('/')
                    .is_some_and(|p| p.split('/').all(safe_component))
            {
                return Err(INVALID);
            }
            continue;
        }
        let size = entry.size();
        if !allowed(&name) || (size == 0 && REQUIRED.contains(&name.as_str())) {
            return Err(INVALID);
        }
        remaining = remaining.checked_sub(size).ok_or(INVALID)?;
        if let Some((parent, _)) = name.rsplit_once('/') {
            payload.ensure_dir_all(parent).map_err(|_| DISK)?;
        }
        let mut dest = payload.create(&name).map_err(|_| DISK)?;
        let hash = stream(&mut entry, &mut dest, size, stop).map_err(|_| INVALID)?;
        if dest.stream_position().map_err(|_| DISK)? != size {
            return Err(INVALID);
        }
        dest.sync_all().map_err(|_| DISK)?;
        inventory.insert(name, hash);
    }
    if REQUIRED.iter().any(|name| !inventory.contains_key(*name)) {
        return Err(INVALID);
    }
    Ok(inventory)
}

pub(super) fn verified_inventory(stage: &PrivateDir, expected: [u8; 32]) -> io::Result<Inventory> {
    let mut bytes = Vec::new();
    stage
        .open_file("inventory.json")
        .map_err(io::Error::other)?
        .take(4 * 1024 * 1024)
        .read_to_end(&mut bytes)?;
    if digest(&bytes) != expected {
        return Err(io::Error::other(INVALID));
    }
    let files: Inventory = serde_json::from_slice(&bytes)?;
    let payload = stage.open_dir(PAYLOAD).map_err(io::Error::other)?;
    let stop = NativeToolCancellationToken::default();
    if REQUIRED.iter().any(|name| !files.contains_key(*name)) {
        return Err(io::Error::other(INVALID));
    }
    for (name, hash) in &files {
        if !allowed(name) {
            return Err(io::Error::other(INVALID));
        }
        let file = payload.open_file(name).map_err(io::Error::other)?;
        if stream(file, io::sink(), MAX_EXPANDED, &stop)? != *hash {
            return Err(io::Error::other(INVALID));
        }
    }
    Ok(files)
}
