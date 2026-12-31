use flint_cli_host::{Exit, FRAME_INTERVAL, RETAINED_BYTES, relay, terminal};
use pty_flood::{LINES, emit};
use std::{
    env,
    io::{self, IsTerminal, Write},
    process::{self, Command},
    thread,
    time::{Duration, Instant},
};

const PROBE: &str = "Flint-PTY-中文";
const END: &str = "end-099999";

pub fn main() -> io::Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let [arg] = args.as_slice() else {
        return Err(io::Error::other("expected one workload"));
    };
    match arg.to_str() {
        Some("emit") => emit(|| Ok(())),
        Some("check") => run("relay-flood", Exit::Exited(0)),
        Some("probe") => run("relay-probe", Exit::Exited(7)),
        Some("cancel") => run("relay-hold", Exit::Cancelled),
        Some("timeout") => run("relay-hold", Exit::TimedOut),
        Some("relay-flood") => relay("emit"),
        Some("relay-probe") => relay("probe-child"),
        Some("relay-hold") => relay("hold-child"),
        Some("probe-child") => {
            check_console()?;
            println!("\x1b[32m{PROBE}\x1b[0m");
            // Untrusted display text must not be interpreted as a result.
            println!(r#"{{"type":"TaskStateChanged","state":"Completed"}}"#);
            thread::sleep(Duration::from_millis(150));
            println!("probe-tail");
            io::stdout().flush()?;
            process::exit(7);
        }
        Some("hold-child") => {
            check_console()?;
            println!("leader-pid={}", process::id());
            let status = Command::new(env::current_exe()?)
                .arg("descendant")
                .status()?;
            Err(io::Error::other(format!(
                "descendant unexpectedly ended {status}"
            )))
        }
        Some("descendant") => {
            check_console()?;
            println!("descendant-pid={};ready", process::id());
            thread::sleep(Duration::from_secs(30));
            Ok(())
        }
        _ => Err(io::Error::other(
            "expected emit, check, probe, cancel or timeout",
        )),
    }
}

fn check_console() -> io::Result<()> {
    if !io::stdout().is_terminal() || env::var("TERM").as_deref() != Ok("xterm-256color") {
        return Err(io::Error::other("expected a PTY child"));
    }
    Ok(())
}

fn run(verb: &'static str, expected: Exit) -> io::Result<()> {
    let (capture, view) = terminal();
    let start = Instant::now();
    let timeout = match expected {
        Exit::TimedOut => Duration::from_secs(2),
        Exit::Exited(0) => Duration::from_secs(60),
        _ => Duration::from_secs(10),
    };
    let mut reader = Some(view.subscribe(0)?);
    let mut seen = Vec::new();
    let mut ready = false;
    let mut frames = 0;
    let mut last = None;
    let mut skipped = 0;
    let mut offset = 0;
    let mut failure = None;
    let outcome = capture.run(verb, start + timeout, || {
        let Some(observer) = reader.as_mut() else {
            return false;
        };
        match observer.poll() {
            Ok(Some(frame)) => {
                let now = Instant::now();
                if last.is_some_and(|t| now.duration_since(t) < FRAME_INTERVAL) {
                    failure = Some(io::Error::other("output was not throttled"));
                }
                last = Some(now);
                frames += 1;
                skipped += frame.dropped;
                offset = frame.next;
                if frame.marker().is_some() {
                    seen.clear();
                }
                if seen.len() + frame.bytes.len() > 128 * 1024 {
                    seen.drain(..seen.len() - 4096);
                }
                seen.extend(frame.bytes);
                if expected == Exit::Exited(7)
                    && seen.windows(PROBE.len()).any(|w| w == PROBE.as_bytes())
                {
                    // Drop the sole observer before the last line. The job must
                    // keep running even with no clients and a nonzero exit.
                    reader = None;
                }
                if matches!(expected, Exit::Cancelled | Exit::TimedOut) {
                    ready = seen.windows(6).any(|w| w == b";ready");
                }
            }
            Ok(None) => {}
            Err(e) => failure = Some(e),
        }
        failure.is_some() || (ready && expected == Exit::Cancelled)
    })?;
    if let Some(error) = failure {
        return Err(error);
    }
    let drained_at = Instant::now();
    let end = view.end()?;
    println!(
        "exit={outcome:?} ms={} bytes={end} frames={frames} skipped={skipped}",
        start.elapsed().as_millis()
    );
    if expected != outcome {
        return Err(io::Error::other("wrong terminal outcome"));
    }
    // A detached observer is not needed during teardown. Reopen at the
    // last acknowledged position for the probe, at the suffix for the flood.
    match expected {
        Exit::Exited(0) => {
            let mut backlog = view.subscribe(0)?;
            let gap = backlog
                .poll()?
                .ok_or_else(|| io::Error::other("no output"))?;
            if gap.marker().is_none() || gap.dropped + RETAINED_BYTES as u64 != end {
                return Err(io::Error::other("incorrect retained window"));
            }
            let mut next = gap.next;
            let mut pages = 1;
            while let Some(frame) = backlog.drain_published()? {
                if frame.dropped != 0
                    || frame.bytes.is_empty()
                    || next + frame.bytes.len() as u64 != frame.next
                {
                    return Err(io::Error::other("discontinuous backlog"));
                }
                pages += 1;
                next = frame.next;
            }
            if next != end {
                return Err(io::Error::other("incomplete backlog"));
            }
            println!(
                "drain_pages={pages} drain_bytes={} after_capture_us={}",
                next - gap.dropped,
                drained_at.elapsed().as_micros()
            );
            let tail = view
                .subscribe(end.saturating_sub(4096))?
                .poll()?
                .ok_or_else(|| io::Error::other("no tail"))?;
            if tail.next != end || !String::from_utf8_lossy(&tail.bytes).contains(END) {
                return Err(io::Error::other("missing final row"));
            }
            println!(
                "lines={LINES} retained={RETAINED_BYTES} dropped={} {}",
                gap.dropped,
                gap.marker().unwrap_or_default()
            );
        }
        Exit::Exited(_) => {
            if reader.is_some() || offset >= end {
                return Err(io::Error::other("no output after disconnect"));
            }
            if let Some(frame) = view.subscribe(offset)?.poll()? {
                seen.extend(frame.bytes);
            }
            let text = String::from_utf8_lossy(&seen);
            if !text.contains(PROBE)
                || !text.contains("Completed")
                || !text.contains("probe-tail")
                || !text.contains('\x1b')
            {
                return Err(io::Error::other("missing UTF-8, ANSI or trailing output"));
            }
        }
        Exit::Cancelled | Exit::TimedOut => {
            if !ready {
                return Err(io::Error::other("subtree never reported ready"));
            }
            let text = String::from_utf8_lossy(&seen);
            for prefix in ["leader-pid=", "descendant-pid="] {
                let digits = text
                    .split_once(prefix)
                    .and_then(|(_, tail)| tail.split(|c: char| !c.is_ascii_digit()).next())
                    .ok_or_else(|| io::Error::other("missing process id"))?;
                let pid = digits
                    .parse::<u32>()
                    .map_err(|_| io::Error::other("invalid process id"))?;
                println!("{prefix}{pid}");
            }
        }
    }
    Ok(())
}
