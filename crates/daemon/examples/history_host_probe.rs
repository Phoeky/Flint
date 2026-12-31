//! Release probe for the trusted, in-process `SessionHistory` JSON path.
//! Timed work starts before request construction and ends after decoding and
//! validating the complete `HistoryPage`; it is not a socket or UI measurement.
#[path = "support/history_probe_support.rs"]
mod support;
use flint_daemon::SessionHistory;
use flint_protocol::{HistoryPage, HistoryQuery};
use std::{
    env,
    hint::black_box,
    io::{self, Write},
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};
use support::{Expected, LIMIT, Result, SESSION, expected, fixture_seed, validate};

fn backend(error: flint_protocol::BackendError) -> Box<dyn std::error::Error> {
    io::Error::other(format!("history host rejected the probe query: {error:?}")).into()
}

fn sample(
    runtime: &tokio::runtime::Runtime,
    service: &SessionHistory,
    expected: &[Expected],
) -> Result<Duration> {
    let started = Instant::now();
    let request = HistoryQuery {
        session_id: SESSION.into(),
        before: None,
        limit: LIMIT,
    };
    let encoded = serde_json::to_vec(&request)?;
    let response = runtime.block_on(service.query(&encoded)).map_err(backend)?;
    let page: HistoryPage = serde_json::from_slice(&response)?;
    validate(black_box(&page), expected)?;
    Ok(started.elapsed())
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()?)
}

fn window(args: &[std::ffi::OsString]) -> Result<Duration> {
    let seconds = match args.get(3) {
        Some(value) => value
            .to_str()
            .ok_or("window must be a number")?
            .parse::<u64>()?,
        None => 5,
    };
    if !(1..=60).contains(&seconds) {
        return Err("window seconds must be between 1 and 60".into());
    }
    Ok(Duration::from_secs(seconds))
}

fn main() -> Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let mode = args
        .first()
        .and_then(|value| value.to_str())
        .ok_or("expected latency, idle or load")?;
    let root = PathBuf::from(args.get(1).ok_or("expected HeavyDB-v1 directory")?);
    if !root.is_dir() {
        return Err("HeavyDB-v1 directory does not exist".into());
    }
    let expected = expected(fixture_seed(&root)?);
    let runtime = runtime()?;
    match mode {
        "latency" => {
            let mut output = io::BufWriter::new(io::stdout().lock());
            writeln!(output, "mode,index,query_ns")?;
            for index in 0..100 {
                let service = SessionHistory::bind(&root, SESSION)?;
                let elapsed = sample(&runtime, &service, &expected)?;
                writeln!(output, "fresh,{index},{}", elapsed.as_nanos())?;
                runtime.block_on(service.shutdown())?;
            }
            let service = SessionHistory::bind(&root, SESSION)?;
            sample(&runtime, &service, &expected)?;
            for index in 0..1000 {
                let elapsed = sample(&runtime, &service, &expected)?;
                writeln!(output, "warm,{index},{}", elapsed.as_nanos())?;
            }
            output.flush()?;
            runtime.block_on(service.shutdown())?;
        }
        "idle" => {
            let service = SessionHistory::bind(&root, SESSION)?;
            sample(&runtime, &service, &expected)?;
            thread::sleep(window(&args)?);
            runtime.block_on(service.shutdown())?;
        }
        "load" => {
            let service = SessionHistory::bind(&root, SESSION)?;
            let started = Instant::now();
            let mut pages = 0_u64;
            while started.elapsed() < window(&args)? {
                sample(&runtime, &service, &expected)?;
                pages += 1;
            }
            runtime.block_on(service.shutdown())?;
            println!("{pages} complete HistoryPage reads");
        }
        _ => return Err("expected latency, idle or load".into()),
    }
    Ok(())
}
