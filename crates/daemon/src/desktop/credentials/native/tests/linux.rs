//! Exercise the actual helper in a disposable D-Bus session. Never lock the
//! desktop user's collection or pass a value to a helper on its command line.
use super::{Action, Backend, Entry, MAX, PART, SAMPLE, System};
use crate::desktop::{Desktop, credentials};
use flint_protocol::{ByokFormat, DesktopCommand, ProviderConfig};
use std::{env, process::Command, time::Instant};

type Test = Result<(), Box<dyn std::error::Error>>;
const STAGE: &str = "FLINT_PRIVATE_KEYRING_STAGE";

#[test]
fn secret_service_restart_rotation_removal_and_failures() -> Test {
    if let Some(stage) = env::var_os(STAGE) {
        return exercise(stage.to_str().ok_or("invalid stage")?);
    }
    let home = tempfile::tempdir()?;
    std::fs::set_permissions(
        home.path(),
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )?;
    let test = std::thread::current();
    // Each stage reopens SQLite in a new process. The private bus and the
    // unlocked collection live across processes, just as on a desktop restart.
    let status = Command::new("/usr/bin/timeout")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", home.path())
        .env("XDG_RUNTIME_DIR", home.path())
        .current_dir(home.path())
        .args(["-k", "2", "40", "dbus-run-session", "--", "sh", "-ec"])
        .arg(r#"
            umask 077
            head -c 24 /dev/urandom | base64 | tr -d '\n' |
                gnome-keyring-daemon --unlock --components=secrets >/dev/null
            gnome-keyring-daemon --start --components=secrets >/dev/null
            collection=/org/freedesktop/secrets/collection/login
            service() { gdbus call --session --dest org.freedesktop.secrets "$@"; }
            locked() {
                service --object-path "$collection" --method org.freedesktop.DBus.Properties.Get org.freedesktop.Secret.Collection Locked
            }
            test "$(locked)" = '(<false>,)'
            run() { FLINT_PRIVATE_KEYRING_STAGE="$1" "$2" --exact "$3"; }
            run create "$1" "$2"
            DBUS_SESSION_BUS_ADDRESS="unix:path=$HOME/missing" run unavailable "$1" "$2"
            run rotate "$1" "$2"
            service --object-path /org/freedesktop/secrets --method org.freedesktop.Secret.Service.Lock "['$collection']" >/dev/null
            test "$(locked)" = '(<true>,)'
            run locked "$1" "$2"
            test "$(locked)" = '(<true>,)'
        "#)
        .arg("isolated-keyring")
        .arg(env::current_exe()?)
        .arg(test.name().ok_or("missing test name")?)
        .status()?;
    assert!(status.success(), "isolated keyring test failed: {status}");
    Ok(())
}

fn exercise(stage: &str) -> Test {
    let mut desktop = Desktop::open(&env::current_dir()?.join("store"))?;
    let make_provider = || ProviderConfig {
        id: "local".into(),
        name: "本机".into(),
        format: ByokFormat::OpenAiCompatible,
        base_url: "http://127.0.0.1:1234/v1".into(),
        enabled: true,
    };
    let save = |value: String| DesktopCommand::SaveProvider {
        provider: make_provider(),
        credential: Some(value),
    };
    let provider = make_provider();
    let record = |desktop: &Desktop| desktop.owner.history.protected_key(&provider.id);
    let read = |desktop: &Desktop| credentials::key_for(&desktop.owner.history, &provider);
    let original = || "z".repeat(MAX);
    let assert_removed = |bytes: &[u8]| {
        let entry = Entry::parse(&credentials::binding(&provider).expect("binding"), bytes)
            .expect("reference");
        for index in 0..entry.size.div_ceil(PART) {
            let end = Instant::now() + std::time::Duration::from_secs(3);
            assert!(
                System
                    .execute(&entry.account(index), Action::Lookup, end)
                    .is_err()
            );
        }
    };
    match stage {
        "create" => {
            desktop.update(save(original())).expect("write");
            assert_eq!(record(&desktop)?.ok_or("missing reference")?.len(), 22);
        }
        "rotate" => {
            let old = record(&desktop)?.ok_or("missing original")?;
            assert!(read(&desktop).expect("read").occurs_in(&original()));
            desktop.update(save(SAMPLE.to_owned())).expect("rotate");
            let new = record(&desktop)?.ok_or("missing replacement")?;
            assert!(old != new);
            assert_removed(&old);
            assert!(read(&desktop).expect("read").occurs_in(SAMPLE));
            desktop
                .update(DesktopCommand::RemoveProvider {
                    provider_id: provider.id.to_owned(),
                })
                .expect("delete");
            assert!(record(&desktop)?.is_none());
            assert_removed(&new);
            desktop.update(save(original())).expect("write");
        }
        "locked" | "unavailable" => {
            let old = record(&desktop)?.ok_or("missing reference")?;
            assert!(read(&desktop).is_err());
            assert!(desktop.update(save(SAMPLE.to_owned())).is_err());
            assert!(record(&desktop)?.as_deref() == Some(old.as_slice()));
        }
        _ => return Err("unexpected keyring test stage".into()),
    }
    desktop.shutdown()?;
    Ok(())
}
