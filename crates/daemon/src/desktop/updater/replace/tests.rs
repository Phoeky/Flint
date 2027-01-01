use super::*;
use crate::desktop::updater::{
    NativeToolCancellationToken,
    package::{REQUIRED, checksum, digest},
    releases::{SUMS, bundle},
};
use std::io::Cursor;
use zip::{ZipWriter, write::SimpleFileOptions};

type Test = Result<(), Box<dyn std::error::Error>>;
const VERSION: &str = "0.2.0-alpha";

fn archive(
    root: &Path,
    extra: Option<&str>,
    corrupt: bool,
) -> Result<Stage, Box<dyn std::error::Error>> {
    let mut stage = Stage::at(root)?;
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    let prefix = bundle(VERSION);
    for entry in REQUIRED.iter().copied().chain(extra) {
        writer.start_file(format!("{prefix}/{entry}"), SimpleFileOptions::default())?;
        writer.write_all(b"new")?;
    }
    let bytes = writer.finish()?.into_inner();
    let hash = hex::encode(if corrupt {
        digest(b"other archive")
    } else {
        digest(&bytes)
    });
    let name = format!("{prefix}.zip");
    stage.save_checksums(&name, format!("{hash}  {name}\n").as_bytes())?;
    if corrupt {
        // A valid archive with a matching forged on-disk manifest must fail.
        fs::write(
            stage.path.join(SUMS),
            format!("{}  {name}\n", hex::encode(digest(&bytes))),
        )?;
    }
    stage.create(&name)?.write_all(&bytes)?;
    Ok(stage)
}

fn ready(root: &Path) -> Result<Stage, Box<dyn std::error::Error>> {
    Ok(archive(root, None, false)?.prepare(VERSION, &NativeToolCancellationToken::default())?)
}

#[test]
fn rejects_corruption_ambiguous_checksums_and_zip_slip() -> Test {
    let tmp = tempfile::tempdir()?;
    let hash = "0".repeat(64);
    assert!(checksum(format!("{hash}  update.zip.bak").as_bytes(), "update.zip").is_err());
    assert!(
        checksum(
            format!("{hash}  update.zip\n{hash}  update.zip").as_bytes(),
            "update.zip"
        )
        .is_err()
    );
    let stop = NativeToolCancellationToken::default();
    assert!(
        archive(tmp.path(), None, true)?
            .prepare(VERSION, &stop)
            .is_err()
    );
    for path in [
        "../escape.dll",
        r"..\escape.dll",
        "data/flutter_assets/../../escape.dll",
        "C:/escape.dll",
        "/escape.dll",
        "data/flutter_assets/nul.txt",
        "data/flutter_assets/file:stream",
        "history.sqlite3",
        "Uninstall.exe",
    ] {
        assert!(
            archive(tmp.path(), Some(path), false)?
                .prepare(VERSION, &stop)
                .is_err(),
            "{path}"
        );
    }
    assert_eq!(fs::read_dir(tmp.path())?.count(), 0);
    Ok(())
}

#[test]
fn staged_tampering_and_mid_swap_failure_preserve_originals() -> Test {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    fs::write(root.join("flint.exe"), "old")?;
    fs::write(root.join("history.sqlite3"), "untouched")?;
    let stage = ready(root)?;
    let apply = || {
        replace(
            root,
            &stage.path,
            stage.inventory,
            VERSION,
            "Software\\FlintMissingTestKey",
            || panic!("must not start"),
        )
    };
    let image = stage.path.join(PAYLOAD).join("flint.exe");
    fs::write(&image, "bad")?;
    assert!(apply().is_err());
    assert!(!root.join("bin").exists());
    fs::write(&image, "new")?;
    fs::create_dir(root.join("flint_pipe.dll"))?;
    assert!(apply().is_err());
    assert_eq!(fs::read_to_string(root.join("flint.exe"))?, "old");
    assert_eq!(
        fs::read_to_string(root.join("history.sqlite3"))?,
        "untouched"
    );
    assert!(!root.join("bin").exists());
    assert!(!root.join("data").exists());
    assert!(!root.join("flint-daemon.exe").exists());
    Ok(())
}

struct TestKey(String);
impl Drop for TestKey {
    fn drop(&mut self) {
        RegKey::predef(HKEY_CURRENT_USER)
            .delete_subkey(&self.0)
            .expect("delete isolated test key");
    }
}

#[test]
fn only_abandoned_stages_are_reaped_and_interrupted_swaps_recover() -> Test {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let mut abandoned = ready(root)?;
    let abandoned_path = abandoned.path.clone();
    assert!(pending(root)?.is_none());
    assert!(abandoned_path.exists());
    abandoned.handed_off = true;
    drop(abandoned);
    assert!(pending(root)?.is_none());
    assert!(!abandoned_path.exists());

    fs::write(root.join("bin-user.txt"), "user")?;
    fs::create_dir(root.join("data"))?;
    fs::write(root.join("data/app.so"), "old")?;
    let mut stage = ready(root)?;
    let dir = PrivateDir::open(&stage.path)?;
    let files = package::verified_inventory(&dir, stage.inventory)?;
    let journal = Journal::prepare(root, &stage.path, &files, None, None)?;
    for (index, name) in journal.files.iter().enumerate() {
        journal.install(root, &stage.path, index)?;
        if name == "data/app.so" {
            break;
        }
    }
    assert_eq!(fs::read(root.join("data/app.so"))?, b"new");
    assert!(pending(root).is_err());
    stage.handed_off = true;
    drop(stage);
    drop(journal);
    drop(dir);
    let (path, hash, _lock) = pending(root)?.ok_or("lost journal")?;
    restore(root, &path, hash, ARP)?;
    assert_eq!(fs::read(root.join("data/app.so"))?, b"old");
    assert_eq!(fs::read(root.join("bin-user.txt"))?, b"user");
    assert!(!root.join("bin").exists());
    assert!(!path.join(JOURNAL).exists());
    Ok(())
}

#[test]
fn installer_registration_tracks_only_its_own_root_and_rolls_back_on_launch_failure() -> Test {
    let tmp = tempfile::tempdir()?;
    let root = dunce::canonicalize(tmp.path())?;
    let name = format!(r"Software\FlintUpdateTest-{:016x}", getrandom::u64()?);
    let (key, _) = RegKey::predef(HKEY_CURRENT_USER).create_subkey(&name)?;
    let key_path = TestKey(name);
    key.set_value("InstallLocation", &root.as_os_str())?;
    key.set_value("DisplayVersion", &"old")?;
    fs::write(root.join("flint.exe"), "old")?;
    fs::write(root.join("Uninstall.exe"), "keep")?;
    let portable = tempfile::tempdir()?;
    assert!(registration(portable.path(), &key_path.0)?.is_none());
    for fail in [true, false] {
        let stage = ready(&root)?;
        let mut launched = false;
        let result = replace(
            &root,
            &stage.path,
            stage.inventory,
            VERSION,
            &key_path.0,
            || {
                launched = true;
                assert_eq!(key.get_value::<String, _>("DisplayVersion")?, VERSION);
                assert_eq!(fs::read_to_string(root.join("flint.exe"))?, "new");
                if fail {
                    Err(io::Error::other("launch failed"))
                } else {
                    Ok(())
                }
            },
        );
        assert!(launched);
        assert_eq!(result.is_err(), fail);
        assert_eq!(
            key.get_value::<String, _>("DisplayVersion")?,
            if fail { "old" } else { VERSION }
        );
        assert_eq!(
            fs::read_to_string(root.join("flint.exe"))?,
            if fail { "old" } else { "new" }
        );
        assert_eq!(fs::read_to_string(root.join("Uninstall.exe"))?, "keep");
        assert!(!stage.path.join("backup").exists());
        if fail {
            assert!(managed_value(&key)?.is_none());
        }
    }
    fs::write(root.join("data/keep.txt"), b"user")?;
    fs::write(root.join("data/icudtl.dat"), b"edited")?;
    remove_managed(&root, &key)?;
    assert!(!root.join("flint_pipe.dll").exists());
    assert!(!root.join("data/app.so").exists());
    assert_eq!(fs::read(root.join("data/keep.txt"))?, b"user");
    assert_eq!(fs::read(root.join("data/icudtl.dat"))?, b"edited");
    assert!(root.join("flint.exe").is_file());
    Ok(())
}
