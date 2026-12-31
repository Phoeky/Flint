//! cargo run --release --locked -p seed_heavy_db --example bench_fts5 -- --sessions 10 --turns 1000
//! Turns are distributed across the catalog, with the remainder in the first chats.
use flint_storage::History;
use serde_json::{Value, json};
use std::{env, error::Error, fs, path::Path, time::Instant};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
const LIMIT: u32 = 100;
const QUERIES: [(&str, &str); 4] = [
    ("chinese", "跨页检索"),
    ("english", "rolling checkpoint"),
    ("identifier", "rebuild_index"),
    ("miss", "不存在的记录"),
];

struct Config {
    sessions: u32,
    turns: u32,
    samples: usize,
}

impl Config {
    fn parse(mut args: impl Iterator<Item = String>) -> Result<Self> {
        let mut options = Self {
            sessions: 10,
            turns: 1000,
            samples: 100,
        };
        while let Some(flag) = args.next() {
            let value = args.next().ok_or("missing numeric option")?;
            match flag.as_str() {
                "--sessions" => options.sessions = value.parse()?,
                "--turns" => options.turns = value.parse()?,
                "--samples" => options.samples = value.parse()?,
                _ => return Err("expected --sessions N --turns TOTAL --samples N".into()),
            }
        }
        if !(1..=10_000).contains(&options.turns)
            || !(1..=options.turns).contains(&options.sessions)
            || !(1..=10_000).contains(&options.samples)
        {
            return Err(
                "require 1 <= sessions <= total turns <= 10000 and 1..=10000 samples".into(),
            );
        }
        Ok(options)
    }
}

type Hits = Vec<(String, u32)>;

fn seed(db: &mut History, config: &Config) -> Result<[Hits; QUERIES.len()]> {
    let mut expected = std::array::from_fn(|_| Hits::new());
    let chats = (0..config.sessions)
        .map(|_| db.create_chat().map(|chat| chat.session_id))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let batch = db.begin()?;
    for (index, session) in (0..config.sessions).zip(chats) {
        let count =
            config.turns / config.sessions + u32::from(index < config.turns % config.sessions);
        // Spread known matches over the catalog without truncating any result set.
        // The first prompt doubles as the chat title, so only answers carry needles.
        let selected = index.is_multiple_of(config.sessions.div_ceil(LIMIT));
        for turn in 1..=count {
            let user = format!("模块 {index} 第 {turn} 轮，复核分页和本地缓存。");
            let mut answer =
                format!("检查第 {turn} 页。Review cache entry_{index} and page order.");
            if selected {
                for (kind, position) in [1, count.div_ceil(2), count].into_iter().enumerate() {
                    if turn == position {
                        answer.push(' ');
                        answer.push_str(QUERIES[kind].1);
                        expected[kind].push((session.to_owned(), turn));
                    }
                }
            }
            batch.add_turn(&session, turn, &user, &answer)?;
        }
    }
    batch.commit()?;
    for hits in &mut expected {
        hits.sort_unstable();
    }
    Ok(expected)
}

fn query(db: &History, kind: &str, phrase: &str, expected: &Hits, samples: usize) -> Result<Value> {
    let mut times = Vec::with_capacity(samples);
    for run in 0..=samples {
        let start = Instant::now();
        let hits = db.search_history(phrase, None, LIMIT)?;
        let elapsed = start.elapsed();
        if run != 0 {
            times.push(elapsed);
        }
        let mut actual = hits
            .into_iter()
            .map(|hit| (hit.session_id, hit.turn_no))
            .collect::<Hits>();
        actual.sort_unstable();
        if &actual != expected {
            return Err(format!("unexpected {kind} results at sample {run}").into());
        }
    }
    times.sort_unstable();
    let percentile = |p: usize| times[(samples * p).div_ceil(100) - 1].as_nanos() as f64 / 1000.0;
    Ok(json!({
        "kind": kind, "query": phrase, "hits": expected.len(), "consistent": true,
        "p50_us": percentile(50), "p95_us": percentile(95),
        "p99_us": percentile(99), "max_us": percentile(100)
    }))
}

fn run(config: &Config) -> Result<Value> {
    let tmp = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../TMP");
    fs::create_dir_all(&tmp)?;
    let sample = tempfile::Builder::new().prefix("fts5-").tempdir_in(tmp)?;
    let root = sample.path();
    let start = Instant::now();
    let mut db = History::open(root)?;
    db.init_desktop()?;
    let expected = seed(&mut db, config)?;
    let build = start.elapsed();
    // The final SQLite connection checkpoints the WAL on close.
    let db_bytes = fs::metadata(root.join("history.sqlite3"))?.len();
    let wal_bytes = fs::metadata(root.join("history.sqlite3-wal"))?.len();
    let mut queries = Vec::new();
    for ((kind, phrase), hits) in QUERIES.into_iter().zip(&expected) {
        queries.push(query(&db, kind, phrase, hits, config.samples)?);
    }
    drop(db);
    let checkpointed_bytes = fs::metadata(root.join("history.sqlite3"))?.len();
    sample.close()?;
    Ok(json!({
        "dataset": "desktop-fts5-v1", "sessions": config.sessions, "turns": config.turns,
        "build_us": build.as_micros(), "indexed_turns_per_second": config.turns as f64 / build.as_secs_f64(),
        "db_bytes": db_bytes, "wal_bytes": wal_bytes, "checkpointed_db_bytes": checkpointed_bytes,
        "samples_per_query": config.samples, "warmups_per_query": 1, "queries": queries
    }))
}

fn main() -> Result<()> {
    let config = Config::parse(env::args().skip(1))?;
    println!("{}", serde_json::to_string_pretty(&run(&config)?)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_and_stress_limits_are_total_turns() -> Result<()> {
        let parse = |s: &str| Config::parse(s.split_whitespace().map(str::to_owned));
        let default = parse("")?;
        assert_eq!(
            (default.sessions, default.turns, default.samples),
            (10, 1000, 100)
        );
        assert_eq!(parse("--sessions 100 --turns 10000")?.turns, 10_000);
        for invalid in [
            "--turns 10001",
            "--sessions 0",
            "--sessions 4 --turns 3",
            "--samples 0",
            "--samples 10001",
            "--turns",
            "--bad 1",
        ] {
            assert!(parse(invalid).is_err(), "{invalid}");
        }
        Ok(())
    }

    #[test]
    fn same_hit_count_with_the_wrong_turn_is_rejected() -> Result<()> {
        let tmp = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../TMP");
        fs::create_dir_all(&tmp)?;
        let dir = tempfile::Builder::new()
            .prefix("fts5-test-")
            .tempdir_in(tmp)?;
        let mut db = History::open(dir.path())?;
        db.init_desktop()?;
        let config = Config {
            sessions: 2,
            turns: 5,
            samples: 1,
        };
        let [chinese, english, identifier, miss] = seed(&mut db, &config)?;
        assert_eq!(chinese, [("chat-1".into(), 1), ("chat-2".into(), 1)]);
        assert_eq!(english, [("chat-1".into(), 2), ("chat-2".into(), 1)]);
        assert_eq!(identifier, [("chat-1".into(), 3), ("chat-2".into(), 2)]);
        assert!(miss.is_empty());
        let (kind, phrase) = QUERIES[0];
        query(&db, kind, phrase, &chinese, 1)?;
        assert!(query(&db, kind, phrase, &english, 1).is_err());
        drop(db);
        dir.close()?;
        Ok(())
    }
}
