//! Release probe for the real local history IPC boundary. Timed work starts
//! before request construction and ends after decoding and validating the
//! complete HistoryPage received over the local endpoint.
#[path = "support/history_probe_support.rs"]
mod support;
use flint_daemon::{LocalHistoryClient, LocalHistoryEndpoint};
use flint_protocol::{HistoryPage, HistoryQuery};
use std::{
    env,
    hint::black_box,
    io::{self, Write},
    path::PathBuf,
    time::{Duration, Instant},
};
use support::{Expected, LIMIT, Result, SESSION, expected, fixture_seed, validate};

fn sample(client: &mut LocalHistoryClient, expected: &[Expected]) -> Result<Duration> {
    let started = Instant::now();
    let request = HistoryQuery {
        session_id: SESSION.into(),
        before: None,
        limit: LIMIT,
    };
    let encoded = serde_json::to_vec(&request)?;
    let response = client.query(&encoded)?;
    let page: HistoryPage = serde_json::from_slice(&response)?;
    validate(black_box(&page), expected)?;
    Ok(started.elapsed())
}

fn window(args: &[std::ffi::OsString]) -> Result<Duration> {
    let seconds = match args.get(3) {
        Some(value) => value
            .to_str()
            .ok_or("window must be a number")?
            .parse::<u64>()?,
        None => 5,
    };
    if !(1..=62).contains(&seconds) {
        return Err("window seconds must be between 1 and 62".into());
    }
    Ok(Duration::from_secs(seconds))
}

fn main() -> Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let mode = args
        .first()
        .and_then(|value| value.to_str())
        .ok_or("expected latency or load")?;
    if mode == "endpoint" {
        let directory = PathBuf::from(args.get(1).ok_or("expected local IPC directory")?);
        println!(
            "{}",
            LocalHistoryEndpoint::for_directory(&directory)?
                .path()
                .display()
        );
        return Ok(());
    }
    let fixture = PathBuf::from(args.get(1).ok_or("expected HeavyDB-v1 directory")?);
    let ipc_dir = PathBuf::from(args.get(2).ok_or("expected local IPC directory")?);
    if !fixture.is_dir() {
        return Err("HeavyDB-v1 directory does not exist".into());
    }
    let expected = expected(fixture_seed(&fixture)?);
    let endpoint = LocalHistoryEndpoint::for_directory(&ipc_dir)?;
    match mode {
        "first" => {
            let mut client = LocalHistoryClient::connect(&endpoint)?;
            let elapsed = sample(&mut client, &expected)?;
            println!("{}", elapsed.as_nanos());
        }
        "idle" => {
            let mut client = LocalHistoryClient::connect(&endpoint)?;
            let elapsed = sample(&mut client, &expected)?;
            println!("ready");
            io::stdout().flush()?;
            std::thread::sleep(window(&args)?);
            println!("{}", elapsed.as_nanos());
        }
        "latency" => {
            let mut output = io::BufWriter::new(io::stdout().lock());
            writeln!(output, "mode,index,query_ns")?;
            for index in 0..100 {
                let mut client = LocalHistoryClient::connect(&endpoint)?;
                let elapsed = sample(&mut client, &expected)?;
                writeln!(output, "fresh,{index},{}", elapsed.as_nanos())?;
            }
            let mut client = LocalHistoryClient::connect(&endpoint)?;
            let initial = sample(&mut client, &expected)?;
            writeln!(output, "warmup,0,{}", initial.as_nanos())?;
            for index in 0..1000 {
                let elapsed = sample(&mut client, &expected)?;
                writeln!(output, "warm,{index},{}", elapsed.as_nanos())?;
            }
            output.flush()?;
        }
        "load" => {
            let mut client = LocalHistoryClient::connect(&endpoint)?;
            let mut trace = args
                .get(4)
                .map(std::fs::File::create_new)
                .transpose()?
                .map(io::BufWriter::new);
            if let Some(output) = &mut trace {
                writeln!(output, "query_ns")?;
            }
            println!("ready");
            io::stdout().flush()?;
            let started = Instant::now();
            let mut pages = 0_u64;
            while started.elapsed() < window(&args)? {
                let elapsed = sample(&mut client, &expected)?;
                if let Some(output) = &mut trace {
                    writeln!(output, "{}", elapsed.as_nanos())?;
                }
                pages += 1;
            }
            if let Some(output) = &mut trace {
                output.flush()?;
            }
            println!("{pages} complete HistoryPage reads");
        }
        _ => return Err("expected latency, idle or load".into()),
    }
    Ok(())
}
