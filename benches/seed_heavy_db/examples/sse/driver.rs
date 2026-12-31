//! Locked flint-core benchmark driver. Build and launch via the bench_sse example.
mod corpus;

use corpus::{Corpus, metadata};
use flint_core::{ByokSseDecoder, ProviderFormat};
use serde_json::{Value, json};
use std::{
    env,
    error::Error,
    time::{Duration, Instant},
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
const FORMATS: [ProviderFormat; 4] = [
    ProviderFormat::OpenAiCompatible,
    ProviderFormat::OpenAiResponses,
    ProviderFormat::Anthropic,
    ProviderFormat::Gemini,
];

fn measure(stream: &Corpus, packet: usize, iterations: usize) -> Result<Value> {
    let wire = stream.wire.as_bytes();
    let boundaries = (packet..wire.len()).step_by(packet);
    let utf8_splits = boundaries
        .clone()
        .filter(|&offset| !stream.wire.is_char_boundary(offset))
        .count();
    let crlf_splits = boundaries
        .filter(|&offset| &wire[offset - 1..=offset] == b"\r\n")
        .count();
    if utf8_splits == 0 || crlf_splits == 0 {
        return Err(format!(
            "{:?}/{packet} must split both UTF-8 and CRLF",
            stream.format
        )
        .into());
    }
    let mut events = Vec::with_capacity(80);
    let mut elapsed = Duration::ZERO;
    let mut event_count = 0;
    for run in 0..=iterations {
        events.clear();
        let mut decoder = ByokSseDecoder::new(stream.format, metadata());
        let start = Instant::now();
        for chunk in wire.chunks(packet) {
            events.extend(decoder.push(chunk)?);
        }
        events.extend(decoder.finish()?);
        let duration = start.elapsed();
        stream.verify(&events)?;
        if run != 0 {
            elapsed += duration;
            event_count += events.len();
        }
    }

    // A packet can end several frames. Measure frame latency separately, cutting
    // at both original packet boundaries and frame ends. Never divide a batch time.
    let mut samples = Vec::with_capacity(iterations * stream.frame_ends.len());
    for _ in 0..iterations {
        let mut decoder = ByokSseDecoder::new(stream.format, metadata());
        events.clear();
        let mut cursor = 0;
        for &end in &stream.frame_ends {
            let start = Instant::now();
            while cursor < end {
                let next = end.min((cursor / packet + 1) * packet);
                events.extend(decoder.push(&wire[cursor..next])?);
                cursor = next;
            }
            samples.push(start.elapsed());
        }
        events.extend(decoder.finish()?);
        stream.verify(&events)?;
    }
    samples.sort_unstable();
    let percentile =
        |p: usize| samples[(samples.len() * p).div_ceil(100) - 1].as_nanos() as f64 / 1000.0;
    let seconds = elapsed.as_secs_f64();
    let bytes = wire.len() * iterations;
    let mb_s = bytes as f64 / 1e6 / seconds;
    let events_s = event_count as f64 / seconds;
    let name = match stream.format {
        ProviderFormat::OpenAiCompatible => "openai_chat",
        ProviderFormat::OpenAiResponses => "openai_responses",
        ProviderFormat::Anthropic => "anthropic",
        ProviderFormat::Gemini => "gemini",
    };
    eprintln!(
        "{name:<18} {packet:>6} {mb_s:>9.2} {events_s:>12.0} {:>10.3}",
        percentile(99)
    );
    Ok(json!({
        "protocol": name, "packet_bytes": packet, "utf8_splits_per_stream": utf8_splits,
        "crlf_splits_per_stream": crlf_splits,
        "bytes": bytes, "events": event_count, "elapsed_us": elapsed.as_micros(),
        "mb_per_second": mb_s, "events_per_second": events_s,
        "frame_samples": samples.len(), "p50_frame_us": percentile(50), "p95_frame_us": percentile(95),
        "p99_frame_us": percentile(99), "max_frame_us": percentile(100), "verified": true
    }))
}

fn main() -> Result<()> {
    let args = env::args().skip(1).collect::<Vec<_>>();
    let iterations: usize = match args.as_slice() {
        [] => 100,
        [flag, n] if flag == "--iterations" => n.parse()?,
        _ => return Err("expected --iterations N".into()),
    };
    if !(1..=10_000).contains(&iterations) {
        return Err("iterations must be in 1..=10000".into());
    }
    let mut rows = Vec::new();
    eprintln!("Protocol            bytes      MB/s     events/s     P99 us");
    for format in FORMATS {
        let stream = Corpus::new(format);
        for packet in [37, 128, 1024] {
            rows.push(measure(&stream, packet, iterations)?);
        }
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "dataset":"byok-sse-v1", "iterations":iterations, "warmups":1, "results":rows
        }))?
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use flint_core::ProviderEvent;

    fn bytewise(format: ProviderFormat, wire: &str) -> Result<Vec<ProviderEvent>> {
        let mut decoder = ByokSseDecoder::new(format, metadata());
        let mut events = Vec::new();
        for byte in wire.as_bytes().chunks(1) {
            events.extend(decoder.push(byte)?);
        }
        events.extend(decoder.finish()?);
        Ok(events)
    }

    #[test]
    fn bytewise_decode_detects_corruption_even_with_the_same_event_count() -> Result<()> {
        for format in FORMATS {
            let stream = Corpus::new(format);
            let mut events = bytewise(format, &stream.wire)?;
            stream.verify(&events)?;
            let n = events.len();
            let ProviderEvent::Usage(usage) = &mut events[n - 3] else {
                panic!("missing final usage");
            };
            assert_eq!(usage.output_tokens, Some(64));
            usage.output_tokens = Some(63);
            assert!(stream.verify(&events).is_err());
            let mut events = bytewise(format, &stream.wire)?;
            let ProviderEvent::ToolRound(round) = &mut events[n - 2] else {
                panic!("missing tool call");
            };
            round.calls[0].arguments["topic"] = json!("分");
            assert!(stream.verify(&events).is_err());
        }
        Ok(())
    }

    #[test]
    fn missing_or_changed_chinese_deltas_cannot_pass_verification() -> Result<()> {
        for format in FORMATS {
            let stream = Corpus::new(format);
            for (needle, replacement) in [("思考第0步", "思考第1步"), ("正文第0段", "正文第")]
            {
                let wire = stream.wire.replacen(needle, replacement, 1);
                let events = bytewise(format, &wire)?;
                assert!(stream.verify(&events).is_err());
            }
        }
        Ok(())
    }
}
