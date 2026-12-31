//! Feed a freshly verified HeavyDB fixture via the ordinary durable Ask writer.
//! One cl100k_base token per commit, including whitespace and split code fences.
use flint_protocol::{Confidence, Payload, Usage};
use flint_storage::{AskOutcome, History};
use std::{
    error::Error,
    io::{self, Write},
    path::PathBuf,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
const SESSION: &str = "heavy-v1";
const COUNT: u32 = 6000;
const PERIOD: Duration = Duration::from_millis(5);
const TOKENS: &[(u32, &str)] = &[
    (4061, "Check"),
    (279, " the"),
    (1988, " input"),
    (323, " and"),
    (471, " return"),
    (279, " the"),
    (1828, " next"),
    (907, " value"),
    (382, ".\n\n"),
    (74694, "```"),
    (36888, "rust"),
    (198, "\n"),
    (8998, "fn"),
    (3094, " step"),
    (3764, "(value"),
    (25, ":"),
    (577, " u"),
    (1227, "64"),
    (8, ")"),
    (1492, " ->"),
    (577, " u"),
    (1227, "64"),
    (341, " {\n"),
    (262, "   "),
    (907, " value"),
    (82393, ".wr"),
    (3713, "apping"),
    (2962, "_add"),
    (7, "("),
    (16, "1"),
    (340, ")\n"),
    (534, "}\n"),
    (14196, "``"),
    (19884, "`\n\n"),
];

fn now_us() -> Result<u64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_micros()
        .try_into()?)
}

fn main() -> Result<()> {
    let root = PathBuf::from(
        std::env::args_os()
            .nth(1)
            .ok_or("missing verified fixture")?,
    );
    let probe = History::read_only(&root)?;
    let latest = probe.bounded_page(SESSION, None, 1)?;
    if !root.join("manifest.json").is_file()
        || probe.event_head(SESSION)? != 0
        || !latest.first().is_some_and(|turn| {
            turn.number == 2000
                && turn.user_text == "第 2000 轮：复核工作区 模块-2000 的变更，种子 42。"
        })
    {
        return Err("expected unused HeavyDB-v1 seed 42".into());
    }
    drop(probe);
    let mut db = History::open(&root)?;
    let usage: Usage = serde_json::from_value(serde_json::json!({
        "provider":"fixture", "model":"cl100k_base", "request_id":"replay",
        "role":"Planner", "confidence":"Unknown"
    }))?;
    println!("ready");
    let mut command = String::new();
    io::stdin().read_line(&mut command)?;
    if command.trim() != "run" {
        return Err("replay cancelled".into());
    }
    let mut writer = db.start_streamed_ask(
        SESSION,
        "render",
        "replay",
        "复核流式回放",
        &usage,
        now_us()? / 1000,
    )?;
    let mut output = io::BufWriter::new(io::stdout().lock());
    writeln!(output, "index,token,chars,elapsed_us,unix_us")?;
    let mut answer = String::new();
    let start = Instant::now();
    writeln!(output, "0,0,0,0,{}", now_us()?)?;
    for index in 1..=COUNT {
        let (id, text) = TOKENS[(index as usize - 1) % TOKENS.len()];
        thread::sleep((PERIOD * index).saturating_sub(start.elapsed()));
        writer.record_delta(&Payload::TextDelta { text: text.into() })?;
        answer.push_str(text);
        writeln!(
            output,
            "{index},{id},{},{},{}",
            text.chars().count(),
            start.elapsed().as_micros(),
            now_us()?
        )?;
    }
    // The writer borrows the original request identity through finish().
    writer.record_usage(&Usage {
        confidence: Confidence::Reported,
        output_tokens: Some(COUNT),
        ..usage.clone()
    })?;
    writer.finish(AskOutcome::Answered(&answer), now_us()? / 1000)?;
    output.flush()?;
    if db.event_head(SESSION)? != u64::from(COUNT + 3)
        || !db
            .bounded_page(SESSION, None, 1)?
            .first()
            .is_some_and(|turn| turn.number == 2001 && turn.assistant_text == answer)
    {
        return Err("published replay mismatch".into());
    }
    let mut after = 1;
    while after <= u64::from(COUNT) {
        let limit = (u64::from(COUNT) + 1 - after).min(100) as u32;
        let expected = TOKENS
            .iter()
            .cycle()
            .skip((after as usize - 1) % TOKENS.len());
        let events = db.events_after(SESSION, after, limit)?;
        if events.len() != limit as usize || !events.iter().zip(expected).all(|(event, token)| {
            matches!(&event.payload, Payload::TextDelta { text } if text == token.1)
        }) {
            return Err("durable token sequence mismatch".into());
        }
        after += events.len() as u64;
    }
    // Keep the process alive through the sampler's last synchronized snapshot.
    io::stdin().read_line(&mut command)?;
    Ok(())
}
