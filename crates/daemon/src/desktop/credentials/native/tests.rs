use super::super::{Previous, persist};
use super::*;
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
};

#[cfg(target_os = "linux")]
mod linux;

#[derive(Default)]
struct Memory {
    serial: Cell<u8>,
    items: RefCell<HashMap<String, Vec<u8>>>,
    fail_write: Cell<Option<usize>>,
    truncate: Cell<bool>,
}

impl Backend for Memory {
    fn nonce(&self) -> Result<[u8; 16]> {
        self.serial.set(self.serial.get() + 1);
        Ok([self.serial.get(); 16])
    }
    fn execute(&self, account: &str, action: Action<'_>, end: Instant) -> Result<Vec<u8>> {
        assert!(Instant::now() < end);
        let mut items = self.items.borrow_mut();
        match action {
            Action::Store(bytes) => {
                assert!(items.insert(account.into(), bytes.to_vec()).is_none());
                if self.fail_write.get() == Some(items.len()) {
                    return Err(failed());
                }
            }
            Action::Remove => {
                items.remove(account).ok_or_else(failed)?;
            }
            Action::Lookup => {
                let mut bytes = items.get(account).ok_or_else(failed)?.to_vec();
                if self.truncate.get() {
                    bytes.pop();
                }
                return Ok(bytes);
            }
        }
        Ok(Vec::new())
    }
}

const SAMPLE: &str = concat!("sample", "-part", "-one");

#[test]
fn reference_is_opaque_bound_versioned_and_length_checked() {
    let store = Keyring(Memory::default());
    for size in [1, PART, PART + 1, MAX] {
        let text = &SAMPLE.repeat(size.div_ceil(SAMPLE.len()))[..size];
        let record = store.protect(b"one", text).expect("store");
        assert_eq!(record.len(), 22);
        assert!(!record.windows(SAMPLE.len()).any(|w| w == SAMPLE.as_bytes()));
        assert!(store.open(b"one", &record).expect("open").occurs_in(text));
        assert!(store.open(b"other", &record).is_err());
        assert!(store.open(b"one", &record[1..]).is_err());
        let mut changed = record.to_vec();
        changed[7] ^= 1;
        assert!(store.open(b"one", &changed).is_err());
        store.forget(b"one", &record).expect("remove");
        assert!(store.open(b"one", &record).is_err());
        assert!(store.0.items.borrow().is_empty());
    }
    assert!(store.protect(b"one", &"z".repeat(MAX + 1)).is_err());
    assert!(store.protect(b"one", "").is_err());
    assert!(store.protect(b"one", concat!("invalid", "\n")).is_err());
}

#[test]
fn partial_write_and_truncated_read_back_do_not_leave_items() {
    let store = Keyring(Memory::default());
    store.0.fail_write.set(Some(2));
    assert!(store.protect(b"one", &"z".repeat(MAX)).is_err());
    assert!(store.0.items.borrow().is_empty());
    store.0.fail_write.set(None);
    store.0.truncate.set(true);
    assert!(store.protect(b"one", SAMPLE).is_err());
    assert!(store.0.items.borrow().is_empty());
}

#[test]
fn rollback_keeps_previous_item_and_success_retires_it() {
    let store = Keyring(Memory::default());
    let old = store.protect(b"one", SAMPLE).expect("first");
    let previous = || {
        Some(Previous {
            binding: b"one".to_vec(),
            record: old.to_vec(),
        })
    };
    let rotate = || Some(("provider".into(), b"two".to_vec(), SAMPLE.to_owned()));
    assert!(persist(&store, previous(), rotate(), |_| Err(failed())).is_err());
    assert!(store.open(b"one", &old).is_ok());
    assert_eq!(store.0.items.borrow().len(), 1);
    let mut saved = Vec::new();
    persist(&store, previous(), rotate(), |pair| {
        assert!(store.open(b"one", &old).is_ok());
        saved = pair.expect("new item").1.to_vec();
        Ok(())
    })
    .expect("commit");
    assert!(store.open(b"one", &old).is_err());
    assert!(store.open(b"two", &saved).is_ok());
    let previous = Some(Previous {
        binding: b"two".to_vec(),
        record: saved,
    });
    persist(&store, previous, None, |pair| {
        assert!(pair.is_none());
        Ok(())
    })
    .expect("delete");
    assert!(store.0.items.borrow().is_empty());
}

#[test]
fn fixed_helpers_keep_data_off_argv_and_escape_interactive_input() {
    let bytes = concat!("a'", ";$", "\\\"").repeat(PART / 6);
    let (mac, line) = keychain("item", Action::Store(bytes.as_bytes()));
    let (linux, raw) = secret_service("item", Action::Store(bytes.as_bytes()));
    for command in [&mac, &linux] {
        assert!(
            command
                .get_args()
                .all(|s| !s.to_string_lossy().contains(&bytes))
        );
        assert!(
            command
                .get_program()
                .to_string_lossy()
                .starts_with("/usr/bin/")
        );
    }
    assert!(raw == bytes.as_bytes());
    assert!(line.len() < 4096 && line.ends_with(b"\n"));
    let data = line
        .strip_suffix(b"\n")
        .expect("line")
        .rsplit(|b| *b == b' ')
        .next()
        .expect("data");
    assert_eq!(data.len(), bytes.len() * 2);
    assert!(data.iter().all(u8::is_ascii_hexdigit));
    assert_eq!(mac.get_args().collect::<Vec<_>>(), ["-i"]);
    assert!(keychain("item", Action::Lookup).1.is_empty());
    assert!(secret_service("item", Action::Remove).1.is_empty());
}
