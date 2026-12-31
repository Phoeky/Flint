//! cargo run --locked -p pty_flood --example verify_overlap -- DIR START_US END_US [START_US END_US ...]
//! Use same-clock operation pairs. JSON reports partial overlap for diagnosis.
//! Success requires every operation to fit entirely inside the 100,000-row emission.
use pty_flood::timing::Timing;
use std::{env, error::Error, path::Path};

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = env::args_os().skip(1);
    let dir = args.next().ok_or("expected fixture directory")?;
    if args.len() == 0 || !args.len().is_multiple_of(2) {
        return Err("expected one or more pairs of Unix microsecond timestamps".into());
    }
    let timing = Timing::read(Path::new(&dir))?;
    let mut operations = Vec::new();
    let mut valid = true;
    while let Some(start) = args.next() {
        let end = args.next().ok_or("missing end time")?;
        let start: u64 = start.to_str().ok_or("invalid start time")?.parse()?;
        let end: u64 = end.to_str().ok_or("invalid end time")?.parse()?;
        let overlap = timing.overlap_us(start, end)?;
        let contained = overlap == end - start;
        valid &= contained;
        operations.push(format!(
            r#"{{"start_us":{start},"end_us":{end},"overlap_us":{overlap},"contained":{contained}}}"#
        ));
    }
    // Only typed integers and booleans are emitted. No paths or terminal data.
    println!(
        concat!(
            r#"{{"producer_pid":{},"relay_pid":{},"vt_bytes":{},"lines":{},"#,
            r#""emit_start_us":{},"half_us":{},"emit_end_us":{},"eof_us":{},"marker_us":{},"#,
            r#""operations":[{}],"all_contained":{}}}"#
        ),
        timing.producer_pid,
        timing.relay_pid,
        timing.vt_bytes,
        pty_flood::LINES,
        timing.emit_start_us,
        timing.half_us,
        timing.emit_end_us,
        timing.eof_us,
        timing.marker_us,
        operations.join(","),
        valid
    );
    if !valid {
        return Err("operation outside flood emission window".into());
    }
    Ok(())
}
