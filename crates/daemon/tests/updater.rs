//! Run the shipping helper against a disposable portable tree. Child copies of
//! this test binary stand in for both desktop versions and the resident daemon.
#![cfg(windows)]
use aws_lc_rs::digest::{SHA256, digest};
use private_fs::PrivateDir;
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Read, Write},
    os::windows::process::CommandExt,
    path::Path,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

type Test = Result<(), Box<dyn std::error::Error>>;
const ROLE: &str = "FLINT_UPDATE_TEST_ROLE";

fn wait_for(mut ready: impl FnMut() -> bool) -> io::Result<()> {
    let start = Instant::now();
    while !ready() {
        if start.elapsed() > Duration::from_secs(15) {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "updater test timed out",
            ));
        }
        thread::sleep(Duration::from_millis(25));
    }
    Ok(())
}

fn fixture(path: &Path) -> io::Result<Child> {
    fs::copy(std::env::current_exe()?, path)?;
    Command::new(path)
        .env(ROLE, "old")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
}

fn child(role: &str) -> Test {
    match role {
        "old" => {
            io::stdin().read_exact(&mut [0])?;
        }
        "new" => {
            assert_eq!(fs::read("data/app.so")?, b"new");
            assert_eq!(fs::read("personal.txt")?, b"preserved");
            fs::write("restarted", b"ok")?;
            let status = Command::new(std::env::current_dir()?.join("flint-daemon.exe"))
                .env(ROLE, "cleanup")
                .creation_flags(CREATE_NO_WINDOW)
                .status()?;
            assert!(status.success());
            fs::write("complete", b"ok")?;
        }
        "cleanup" => flint_daemon::cleanup_updater(),
        "recovered" => {
            assert_eq!(fs::read("data/app.so")?, b"old");
            assert_eq!(fs::read("personal.txt")?, b"preserved");
            fs::write("restored", b"ok")?;
            thread::sleep(Duration::from_millis(1300));
            fs::write("done", b"ok")?;
        }
        _ => panic!("invalid test role"),
    }
    Ok(())
}

#[test]
fn waits_for_both_processes_then_restarts_and_cleans_the_portable_copy() -> Test {
    if let Ok(role) = std::env::var(ROLE) {
        return child(&role);
    }
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let stage = root.join(".flint-update-0123456789abcdef0123456789abcdef");
    let dir = PrivateDir::ensure(&stage)?;
    dir.create("owner.lock")?
        .write_all(b".flint-update-0123456789abcdef0123456789abcdef")?;
    let payload = dir.create_dir("payload")?;
    let mut files = BTreeMap::new();
    for name in [
        "flint.exe",
        "flint-daemon.exe",
        "bin/flint.exe",
        "flint_pipe.dll",
        "flutter_windows.dll",
        "data/app.so",
        "data/icudtl.dat",
        "data/flutter_assets/AssetManifest.bin",
    ] {
        if let Some((parent, _)) = name.rsplit_once('/') {
            payload.ensure_dir_all(parent)?;
        }
        let mut file = payload.create(name)?;
        if matches!(name, "flint.exe" | "flint-daemon.exe") {
            io::copy(&mut File::open(std::env::current_exe()?)?, &mut file)?;
        } else {
            file.write_all(b"new")?;
        }
        drop(file);
        let bytes = fs::read(stage.join("payload").join(name))?;
        files.insert(name, digest(&SHA256, &bytes).as_ref().to_vec());
    }
    let inventory = serde_json::to_vec(&files)?;
    dir.create("inventory.json")?.write_all(&inventory)?;
    let hash = hex::encode(digest(&SHA256, &inventory));
    io::copy(
        &mut File::open(env!("CARGO_BIN_EXE_flint-daemon"))?,
        &mut dir.create("flint-updater.exe")?,
    )?;
    drop(payload);
    drop(dir);
    fs::write(root.join("personal.txt"), b"preserved")?;
    let mut desktop = fixture(&root.join("flint.exe"))?;
    let mut server = fixture(&root.join("flint-daemon.exe"))?;
    let mut helper = Command::new(stage.join("flint-updater.exe"))
        .arg("apply-update")
        .env(ROLE, "new")
        .current_dir(root)
        .stdin(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()?;
    writeln!(
        helper.stdin.take().ok_or("helper input")?,
        "{} {} 99.0.0 {hash}",
        server.id(),
        desktop.id()
    )?;
    wait_for(|| stage.join("waiting").exists() || helper.try_wait().ok().flatten().is_some())?;
    assert!(stage.join("waiting").exists());
    server.stdin.take().ok_or("daemon input")?.write_all(b"x")?;
    assert!(server.wait()?.success());
    assert!(helper.try_wait()?.is_none());
    assert!(!root.join("data/app.so").exists());
    desktop
        .stdin
        .take()
        .ok_or("desktop input")?
        .write_all(b"x")?;
    assert!(desktop.wait()?.success());
    wait_for(|| helper.try_wait().ok().flatten().is_some())?;
    assert!(helper.wait()?.success());
    wait_for(|| root.join("complete").exists())?;
    assert_eq!(fs::read(root.join("restarted"))?, b"ok");
    assert!(!stage.exists());
    // Simulate an abrupt stop between renames, then use the native runner's
    // recovery entry point. The previous updater process no longer exists.
    wait_for(|| {
        fs::copy(
            env!("CARGO_BIN_EXE_flint-daemon"),
            root.join("flint-daemon.exe"),
        )
        .is_ok()
    })?;
    let dir = PrivateDir::ensure(&stage)?;
    dir.create("owner.lock")?
        .write_all(b".flint-update-0123456789abcdef0123456789abcdef")?;
    dir.create_dir("backup")?.create("0")?.write_all(b"old")?;
    dir.create_dir("payload")?;
    dir.create("waiting")?;
    dir.write_atomic(
        "rollback.json",
        br#"{"previous":null,"managed":null,"dirs":[],"files":["data/app.so"],"created":{}}"#,
    )?;
    drop(dir);
    let mut desktop = fixture(&root.join("flint.exe"))?;
    let status = Command::new(root.join("flint-daemon.exe"))
        .arg("recover-update")
        .arg(desktop.id().to_string())
        .env(ROLE, "recovered")
        .current_dir(root)
        .creation_flags(CREATE_NO_WINDOW)
        .status()?;
    assert_eq!(status.code(), Some(10));
    assert_eq!(fs::read(root.join("data/app.so"))?, b"new");
    desktop
        .stdin
        .take()
        .ok_or("desktop input")?
        .write_all(b"x")?;
    assert!(desktop.wait()?.success());
    wait_for(|| root.join("done").exists())?;
    assert!(root.join("restored").exists());
    assert!(!stage.join("rollback.json").exists());
    Ok(())
}
