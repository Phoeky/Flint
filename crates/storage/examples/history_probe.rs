//! Headless process for the Windows probe. Measure full page creation, not just prepare/seek.
use flint_storage::{History, StoredText};
use std::{
    env,
    error::Error,
    hint::black_box,
    io::{self, Write},
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
const WINDOW: Duration = Duration::from_secs(5);

fn sample(db: &History) -> Result<Duration> {
    let start = Instant::now();
    let page = black_box(db.page("heavy-v1", None, 50)?);
    let elapsed = start.elapsed();
    if page.len() != 50
        || page.iter().enumerate().any(|(i, t)| {
            t.number != 2000 - i as u32 || t.user_text.is_empty() || t.assistant_text.is_empty()
        })
    {
        return Err("expected complete HeavyDB-v1 turns 2000 through 1951".into());
    }
    if !page[1].artifacts.iter().any(|a| {
        matches!(
            a.body,
            StoredText::External {
                bytes: 50_000_000,
                ..
            }
        )
    }) {
        return Err("missing reference to 50MB tool output".into());
    }
    Ok(elapsed)
}

fn main() -> Result<()> {
    let root = PathBuf::from(
        env::args()
            .nth(2)
            .unwrap_or_else(|| "target/HeavyDB-v1".into()),
    );
    match env::args().nth(1).as_deref() {
        Some("idle") => {
            let _db = History::read_only(&root)?;
            thread::sleep(WINDOW);
        }
        Some("load") => {
            let db = History::read_only(&root)?;
            let started = Instant::now();
            let mut pages = 0_u64;
            while started.elapsed() < WINDOW {
                sample(&db)?;
                pages += 1;
            }
            println!("{pages} complete pages");
        }
        Some("latency") => {
            let mut output = io::BufWriter::new(io::stdout().lock());
            writeln!(output, "mode,index,query_ns,open_ns")?;
            // This resets SQLite's connection cache, not the Windows filesystem cache.
            for i in 0..100 {
                let start = Instant::now();
                let db = History::read_only(&root)?;
                let open = start.elapsed();
                let elapsed = sample(&db)?;
                writeln!(
                    output,
                    "fresh,{i},{},{}",
                    elapsed.as_nanos(),
                    open.as_nanos()
                )?;
            }
            let db = History::read_only(&root)?;
            sample(&db)?;
            for i in 0..1000 {
                writeln!(output, "warm,{i},{},0", sample(&db)?.as_nanos())?;
            }
            output.flush()?;
        }
        _ => return Err("expected latency, idle or load".into()),
    }
    Ok(())
}
