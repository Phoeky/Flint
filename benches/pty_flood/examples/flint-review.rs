//! Integration fixture only. Never install as a user adapter. Both processes
//! run from a dedicated temporary fixture directory under the daemon's job.
#[cfg(not(windows))]
fn main() {}

#[cfg(windows)]
use pty_flood::timing::{CONPTY_HEADER, ROWS_HEADER, Timing};

#[cfg(windows)]
fn unix_us(time: std::time::SystemTime) -> std::io::Result<u128> {
    Ok(time
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(std::io::Error::other)?
        .as_micros())
}

#[cfg(windows)]
fn emit_flood() -> std::io::Result<()> {
    use std::{fs::File, io::Write, process, time::SystemTime};

    // Keep file I/O out of the hot path except for the existing live signal.
    let mut half = None;
    let start = SystemTime::now();
    pty_flood::emit(|| {
        half = Some(SystemTime::now());
        File::create_new("flood-half").map(drop)
    })?;
    let end = SystemTime::now();
    let half = half.ok_or_else(|| std::io::Error::other("missing flood midpoint"))?;
    let mut rows = File::create_new("flood-rows.csv")?;
    writeln!(rows, "{ROWS_HEADER}")?;
    writeln!(
        rows,
        "{},{},{},{}",
        process::id(),
        unix_us(start)?,
        unix_us(half)?,
        unix_us(end)?
    )
}

#[cfg(windows)]
fn relay_flood() -> std::io::Result<u32> {
    use std::{
        fs::File,
        io::{self, Write},
        process,
        time::SystemTime,
    };

    let report = flint_cli_host::review_console_report()?;
    if report.exit_code == 0 {
        // Keep teardown bytes separate from the adapter's EOF marker.
        writeln!(io::stderr(), "\nflood-eof")?;
        let marker = SystemTime::now();
        let child = report
            .child_pid
            .ok_or_else(|| io::Error::other("missing ConPTY PID"))?;
        let mut relay = File::create_new("flood-conpty.csv")?;
        writeln!(relay, "{CONPTY_HEADER}")?;
        writeln!(
            relay,
            "{},{child},{},{},{}",
            process::id(),
            report.vt_bytes,
            unix_us(report.eof)?,
            unix_us(marker)?
        )?;
        drop(relay);
        // Check the recorded producer and drain observations after the hot path.
        Timing::read(std::path::Path::new("."))?;
    }
    Ok(report.exit_code)
}

#[cfg(windows)]
fn main() -> std::io::Result<()> {
    use std::{
        env, fs,
        io::{self, IsTerminal, Read, Write},
        os::windows::fs::OpenOptionsExt,
        path::{Path, PathBuf},
        thread,
        time::Duration,
    };
    if !Path::new("isolated-fixture").is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let flood = Path::new("flood").is_file();
    let args: Vec<_> = env::args_os().skip(1).collect();
    match args.as_slice() {
        [verb, tree] if verb == "--flint-review-console" => {
            assert!(io::stdout().is_terminal());
            assert_eq!(env::var("TERM").as_deref(), Ok("xterm-256color"));
            let tree = PathBuf::from(tree);
            assert!(tree.is_absolute() && tree.join(".git").is_file());
            assert_eq!(fs::read_to_string(tree.join("src.txt"))?, "base\n");
            assert_eq!(fs::read_to_string(tree.join("AGENTS.md"))?, "当前规则");
            assert_eq!(fs::read_to_string(tree.join(".gitignore"))?, "generated/\n");
            let _live = fs::File::options()
                .read(true)
                .share_mode(0)
                .open("child-lock")?;
            println!("console");
            println!(r#"{{"type":"ApprovalResolved","approved":true}}"#);
            println!(r#"{{"type":"Text","text":"terminal-only"}}"#);
            println!("password hidden-message");
            println!("\x1b[32m已开始审阅\x1b[0m");
            println!("waiting");
            io::stdout().flush()?;
            if flood {
                return emit_flood();
            }
            for _ in 0..600 {
                if Path::new("finish").is_file() {
                    println!("review-end 中文");
                    io::stdout().flush()?;
                    if Path::new("fail").is_file() {
                        std::process::exit(7);
                    }
                    return Ok(());
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(io::ErrorKind::TimedOut.into())
        }
        [tree] => {
            assert_eq!(env::args_os().len(), 2);
            assert!(env::var_os("PATH").is_none() && env::var_os("USERPROFILE").is_none());
            assert!(Path::new(tree).is_absolute() && Path::new(tree).join(".git").is_file());
            let mut input = String::new();
            io::stdin().take(400000).read_to_string(&mut input)?;
            fs::File::create_new("started")?.write_all(input.as_bytes())?;
            let code = if flood {
                relay_flood()?
            } else {
                flint_cli_host::review_console()?
            };
            println!(r#"{{"type":"Text","text":"有效回答"}}"#);
            println!(r#"{{"type":"End"}}"#);
            io::stdout().flush()?;
            if code != 0 {
                std::process::exit(code.try_into().unwrap_or(1));
            }
            Ok(())
        }
        _ => Err(io::ErrorKind::InvalidInput.into()),
    }
}
