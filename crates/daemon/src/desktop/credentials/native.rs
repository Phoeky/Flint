//! The database holds a version, byte count and random reference only.
//! A fresh reference on every write keeps the prior item usable until commit.
use super::{ApiKey, CredentialStore, Result, rejected};
use std::{
    process::Command,
    time::{Duration, Instant},
};

const MAGIC: &[u8; 4] = b"FKR1";
const MAX: usize = 4096;
// Leave room for fixed fields and hex encoding in security's 4096-byte
// interactive input buffer. Each command runs in a separate process.
const PART: usize = 1800;

fn failed() -> flint_protocol::BackendError {
    rejected("无法使用系统密钥库，请检查系统凭据服务和解锁状态")
}

struct Entry {
    name: String,
    size: usize,
}

impl Entry {
    fn parse(binding: &[u8], record: &[u8]) -> Result<Self> {
        if record.len() != 22 || !record.starts_with(MAGIC) {
            return Err(failed());
        }
        let size = u16::from_be_bytes([record[4], record[5]]) as usize;
        if !(1..=MAX).contains(&size) {
            return Err(failed());
        }
        let mut hash = blake3::Hasher::new_derive_key("Flint desktop keyring item v1");
        hash.update(record);
        hash.update(binding);
        Ok(Self {
            name: hash.finalize().to_hex()[..40].to_owned(),
            size,
        })
    }

    fn account(&self, index: usize) -> String {
        format!("{}-{index}", self.name)
    }
}

enum Action<'a> {
    Store(&'a [u8]),
    Lookup,
    Remove,
}

trait Backend {
    fn nonce(&self) -> Result<[u8; 16]>;
    fn execute(&self, account: &str, action: Action<'_>, end: Instant) -> Result<Vec<u8>>;
}

struct Keyring<B>(B);

impl<B: Backend> Keyring<B> {
    fn read(&self, entry: &Entry, end: Instant) -> Result<Vec<u8>> {
        let mut value = Vec::with_capacity(entry.size);
        for index in 0..entry.size.div_ceil(PART) {
            let part = self.0.execute(&entry.account(index), Action::Lookup, end)?;
            if part.len() != PART.min(entry.size - value.len())
                || !part.iter().all(u8::is_ascii_graphic)
            {
                return Err(failed());
            }
            value.extend_from_slice(&part);
        }
        Ok(value)
    }

    fn remove(&self, entry: &Entry, count: usize) -> Result<()> {
        let end = Instant::now() + Duration::from_millis(900);
        let mut result = Ok(());
        for index in 0..count {
            if self
                .0
                .execute(&entry.account(index), Action::Remove, end)
                .is_err()
            {
                result = Err(failed());
            }
        }
        result
    }
}

impl<B: Backend> CredentialStore for Keyring<B> {
    fn protect(&self, binding: &[u8], value: &str) -> Result<Vec<u8>> {
        if !(1..=MAX).contains(&value.len()) || !value.as_bytes().iter().all(u8::is_ascii_graphic) {
            return Err(failed());
        }
        let mut record = MAGIC.to_vec();
        record.extend_from_slice(&(value.len() as u16).to_be_bytes());
        record.extend_from_slice(&self.0.nonce()?);
        let entry = Entry::parse(binding, &record)?;
        let end = Instant::now() + Duration::from_secs(3);
        for (index, part) in value.as_bytes().chunks(PART).enumerate() {
            if self
                .0
                .execute(&entry.account(index), Action::Store(part), end)
                .is_err()
            {
                // A timeout can follow a successful write. Include that part.
                self.remove(&entry, index + 1)?;
                return Err(failed());
            }
        }
        if !self
            .read(&entry, end)
            .is_ok_and(|bytes| bytes == value.as_bytes())
        {
            self.remove(&entry, entry.size.div_ceil(PART))?;
            return Err(failed());
        }
        Ok(record)
    }

    fn open(&self, binding: &[u8], record: &[u8]) -> Result<ApiKey> {
        let entry = Entry::parse(binding, record)?;
        let bytes = self.read(&entry, Instant::now() + Duration::from_secs(3))?;
        Ok(ApiKey::new(String::from_utf8(bytes).map_err(|_| failed())?))
    }

    fn forget(&self, binding: &[u8], record: &[u8]) -> Result<()> {
        let entry = Entry::parse(binding, record)?;
        self.remove(&entry, entry.size.div_ceil(PART))
    }
}

// Only opaque item names appear in argv. The macOS interactive command has
// fixed syntax and accepts only hex digits for data, never raw user text.
#[cfg(any(target_os = "macos", test))]
fn keychain(account: &str, action: Action<'_>) -> (Command, Vec<u8>) {
    let mut cmd = Command::new("/usr/bin/security");
    cmd.env_clear().current_dir("/");
    let mut input = Vec::new();
    match action {
        Action::Store(bytes) => {
            cmd.arg("-i");
            input.extend_from_slice(
                format!("add-generic-password -s Flint -a {account} -X ").as_bytes(),
            );
            const HEX: &[u8; 16] = b"0123456789abcdef";
            for byte in bytes {
                input.push(HEX[(byte >> 4) as usize]);
                input.push(HEX[(byte & 15) as usize]);
            }
            input.push(b'\n');
        }
        Action::Lookup => {
            cmd.args(["find-generic-password", "-s", "Flint", "-a", account, "-w"]);
        }
        Action::Remove => {
            cmd.args(["delete-generic-password", "-s", "Flint", "-a", account]);
        }
    }
    (cmd, input)
}

#[cfg(any(target_os = "linux", test))]
fn secret_service(account: &str, action: Action<'_>) -> (Command, Vec<u8>) {
    let mut cmd = Command::new("/usr/bin/secret-tool");
    cmd.env_clear().current_dir("/");
    #[cfg(target_os = "linux")]
    for name in ["DBUS_SESSION_BUS_ADDRESS", "XDG_RUNTIME_DIR", "HOME"] {
        if let Some(value) = std::env::var_os(name) {
            cmd.env(name, value);
        }
    }
    let input = match action {
        Action::Store(bytes) => {
            cmd.args(["store", "--label=Flint"]);
            bytes.to_vec()
        }
        Action::Lookup => {
            cmd.arg("lookup");
            Vec::new()
        }
        Action::Remove => {
            cmd.arg("clear");
            Vec::new()
        }
    };
    cmd.args(["application", "flint", "reference", account]);
    (cmd, input)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct System;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn store() -> impl CredentialStore {
    Keyring(System)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Backend for System {
    fn nonce(&self) -> Result<[u8; 16]> {
        use std::io::Read;
        let mut bytes = [0; 16];
        std::fs::File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(&mut bytes))
            .map_err(|_| failed())?;
        Ok(bytes)
    }

    fn execute(&self, account: &str, action: Action<'_>, end: Instant) -> Result<Vec<u8>> {
        #[cfg(target_os = "macos")]
        let lookup = matches!(action, Action::Lookup);
        #[cfg(target_os = "macos")]
        let (command, input) = keychain(account, action);
        #[cfg(target_os = "linux")]
        let (command, input) = secret_service(account, action);
        let output = flint_cli_host::keyring_io(command, &input, end).map_err(|_| failed())?;
        #[cfg(target_os = "macos")]
        if lookup {
            let mut value = output;
            if value.pop() != Some(b'\n') {
                return Err(failed());
            }
            return Ok(value);
        }
        Ok(output)
    }
}

#[cfg(test)]
mod tests;
