//! Phase 5 transport regression. A real ConPTY continues across a period
//! with no clients. No window or presentation latency is measured here.
use super::*;
use flint_cli_host::{FRAME_INTERVAL, RETAINED_BYTES};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const ROWS: usize = 100_000;
const BODY: &str = " Flint ANSI 0123456789abcdefghijklmnopqrstuvwxyz 中文日志 0123456789abcdefghijklmnopqrstuvwxyz";
const ROW_BYTES: usize = "row-000000".len() + BODY.len() + 1;

fn unix_us() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_micros()
}

// Keep the producer, raw ConPTY and client times in the same clock domain.
// Only read the fixed numeric records, never the adapter's prompt file.
fn timing<const N: usize>(dir: &Path, name: &str, header: &str) -> [u128; N] {
    use std::io::Read;
    let mut record = String::new();
    fs::File::open(dir.join(name))
        .unwrap_or_else(|err| panic!("missing {name}: {err}"))
        .take(513)
        .read_to_string(&mut record)
        .expect("timing data");
    assert!(record.len() <= 512 && record.ends_with('\n'));
    let mut lines = record.lines();
    assert_eq!(lines.next(), Some(header));
    let row = lines.next().expect("missing timing record");
    assert!(lines.next().is_none());
    let mut values = row.split(',');
    let result = std::array::from_fn(|_| {
        values
            .next()
            .expect("missing field")
            .parse::<u128>()
            .expect("numeric field")
    });
    assert!(values.next().is_none());
    eprintln!("{name}: {header}\n{row}");
    result
}

fn terminal(after: u64) -> Command {
    Command::ReadTerminal {
        session_id: "chat-1".into(),
        turn_id: "flood".into(),
        after: WireU64(after),
    }
}

fn prepare_diff(client: &mut LocalHistoryClient, root: &Path) -> Test {
    fs::create_dir(root)?;
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let session = workspace(client, root, &listener)?;
    assert_eq!(session, "chat-2");
    let provider = thread::spawn(move || {
        respond(
            &listener,
            &calls(&[(
                "create_file",
                json!({
                    "path": "review.txt", "text": format!("{}末行\n", "变更\n".repeat(3000))
                }),
            )]),
        );
        respond(&listener, &full_body());
    });
    client.command(&send(&session, "edit", "新增文件"))?;
    workflow(
        client,
        &mut SessionCursor {
            session_id: session,
            after: None,
        },
        completed,
    )?;
    provider.join().expect("loopback provider");
    Ok(())
}

fn check_diff(client: &mut LocalHistoryClient) -> Test {
    let Reply::Changes { files, .. } = client.command(&Command::Changes {
        session_id: "chat-2".into(),
        before: None,
    })?
    else {
        panic!("missing changes")
    };
    let [file] = files.as_slice() else {
        panic!("expected one edit")
    };
    assert_eq!(file.path, "review.txt");
    assert_eq!(file.turn_id, "edit");
    let page = |offset| read("chat-2", "edit", &file.diff.call_id, offset);
    let Reply::ArtifactPage {
        text,
        next_offset: Some(next),
    } = client.command(&page(0))?
    else {
        panic!("expected paged diff")
    };
    assert_eq!(text.len(), next as usize);
    assert!(text.contains("--- /dev/null"));
    let Reply::ArtifactPage {
        text: tail,
        next_offset: None,
    } = client.command(&page(next))?
    else {
        panic!("missing diff end")
    };
    assert!((text + &tail).ends_with(&format!("{}+末行\n", "+变更\n".repeat(3000))));
    Ok(())
}

// Derive the expected row independently from the first page's preamble
// and the byte cursor. Eviction must never expose a partial UTF-8 line.
fn row_at(offset: u64, prefix: usize) -> usize {
    let skipped = offset as usize - prefix;
    assert_eq!(skipped % ROW_BYTES, 0);
    skipped / ROW_BYTES
}

fn check_row(line: &str, row: usize) {
    let label = if row + 1 == ROWS { "end" } else { "row" };
    assert_eq!(line, format!("{label}-{row:06}{BODY}"));
}

fn resume_live(
    client: &mut LocalHistoryClient,
    after: u64,
    prefix: usize,
) -> Result<u64, Box<dyn std::error::Error>> {
    let Reply::TerminalPage {
        text,
        next,
        dropped,
        more: true,
        ..
    } = client.command(&terminal(after))?
    else {
        panic!("no live page after reconnect")
    };
    assert_eq!(next.0, after + dropped.0 + text.len() as u64);
    assert!(text.ends_with('\n') && text.len() <= 16 * 1024);
    let first = row_at(after + dropped.0, prefix);
    for (i, line) in text.split_terminator('\n').enumerate() {
        check_row(line, first + i);
    }
    eprintln!(
        "live after={after} dropped={} first_row={first} next={}",
        dropped.0, next.0
    );
    Ok(next.0)
}

fn drain(client: &mut LocalHistoryClient, mut after: u64, prefix: usize) -> Test {
    let start = Instant::now();
    let mut bytes = 0;
    let mut pages = 0;
    let mut row = 0;
    let mut eof = false;
    loop {
        let Reply::TerminalPage {
            text,
            next,
            dropped,
            more,
            ..
        } = client.command(&terminal(after))?
        else {
            panic!("lost terminal")
        };
        assert_eq!(next.0, after + dropped.0 + text.len() as u64);
        assert!(text.ends_with('\n') && text.len() <= 16 * 1024 && text.lines().count() <= 512);
        assert_eq!(dropped.0 > 0, pages == 0);
        if pages == 0 {
            row = row_at(after + dropped.0, prefix);
            eprintln!("resume after={after} dropped={} first_row={row}", dropped.0);
        }
        for line in text.split_terminator('\n') {
            assert!(!eof, "data after adapter marker");
            if row < ROWS {
                check_row(line, row);
                row += 1;
            } else if !line.is_empty() {
                assert_eq!(line, "flood-eof");
                eof = true;
            }
        }
        bytes += text.len();
        pages += 1;
        after = next.0;
        assert!(bytes <= RETAINED_BYTES);
        if !more {
            break;
        }
    }
    assert!(bytes > RETAINED_BYTES - ROW_BYTES);
    assert!(eof && row == ROWS);
    assert!(matches!(client.command(&terminal(after))?,
        Reply::TerminalPage { text, more: false, next, dropped: WireU64(0), .. }
        if text.is_empty() && next.0 == after));
    eprintln!(
        "tail pages={pages} retained={bytes} next={after} drain_us={}",
        start.elapsed().as_micros()
    );
    Ok(())
}

#[test]
fn conpty_flood_survives_disconnect_and_sibling_diff_reads() -> Test {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("project");
    let store = temp.path().join("store");
    let dir = temp.path().join("adapter");
    fixture(&root)?;
    build_review(&dir)?;
    fs::File::create_new(dir.join("flood"))?;
    let server = LocalHistoryServer::desktop(&store)?;
    let mut client = LocalHistoryClient::connect(server.endpoint())?;
    client.command(&Command::AddWorkspace {
        root_path: root.to_string_lossy().into_owned(),
    })?;
    client.command(&Command::Create {
        workspace_id: Some(1),
    })?;
    prepare_diff(&mut client, &temp.path().join("edits"))?;
    drop(client);
    server.shutdown()?;
    register(&store, &root, &dir)?;

    let server = LocalHistoryServer::desktop(&store)?;
    let mut client = LocalHistoryClient::connect(server.endpoint())?;
    let mut cursor = SessionCursor {
        session_id: "chat-1".into(),
        after: None,
    };
    client.command(&Command::SelectCli {
        session_id: cursor.session_id.clone(),
    })?;
    client.command(&ask("flood"))?;
    let (prepare, _, _) = approval(&mut client, &mut cursor, "flood", true, true)?;
    client.command(&prepare)?;
    let (launch, _, _) = approval(&mut client, &mut cursor, "flood", false, true)?;
    assert!(!dir.join("started").exists());
    let start = Instant::now();
    client.command(&launch)?;
    let (after, prefix) = loop {
        let Reply::TerminalPage {
            text,
            next,
            dropped: WireU64(0),
            more: true,
            ..
        } = client.command(&terminal(0))?
        else {
            panic!("expected live output")
        };
        assert_eq!(next.0, text.len() as u64);
        if let Some(prefix) = text.find("row-000000") {
            assert!(text.contains("[redacted sensitive output]"));
            assert!(!text.contains("hidden-message") && !text.contains('\x1b'));
            assert!(text.ends_with('\n') && text.len() <= 16 * 1024);
            for (i, line) in text[prefix..].split_terminator('\n').enumerate() {
                check_row(line, i);
            }
            break (next.0, prefix);
        }
        assert!(start.elapsed() < Duration::from_secs(5), "no flood rows");
        thread::sleep(FRAME_INTERVAL);
    };
    drop(client);
    let detached = start.elapsed();
    let detached_us = unix_us();
    let halfway = dir.join("flood-half");
    assert!(!halfway.try_exists()?, "disconnect missed the first half");
    while !halfway.try_exists()? {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "no offline progress"
        );
        thread::sleep(Duration::from_millis(5));
    }
    let offline = start.elapsed();
    let mut client = LocalHistoryClient::connect(server.endpoint())?;
    let Reply::Sessions { sessions, .. } = client.command(&Command::Sessions {
        before: None,
        archived: None,
    })?
    else {
        panic!("missing sessions")
    };
    assert!(
        sessions
            .iter()
            .any(|s| s.session_id == "chat-1" && s.cli == Some(true))
    );
    let after = resume_live(&mut client, after, prefix)?;
    let diff_start_us = unix_us();
    check_diff(&mut client)?;
    let diff_done_us = unix_us();
    assert!(child_running(&dir)?, "diff did not overlap live ConPTY");
    eprintln!(
        "detach_us={} halfway_us={} diff_done_us={}",
        detached.as_micros(),
        offline.as_micros(),
        start.elapsed().as_micros()
    );
    assert!(client.command(&launch).is_err());
    finish(&mut client, &mut cursor, TaskState::Completed, true)?;
    assert!(!child_running(&dir)?);
    drain(&mut client, after, prefix)?;
    let [producer, begin, half, end] = timing(
        &dir,
        "flood-rows.csv",
        "pid,emit_start_us,half_us,emit_end_us",
    );
    let [relay, child, bytes, eof, marker] = timing(
        &dir,
        "flood-conpty.csv",
        "pid,child_pid,vt_bytes,eof_us,marker_us",
    );
    assert_eq!(producer, child);
    assert!(producer > 0 && relay > 0 && producer != relay);
    assert!(bytes >= (ROWS * ROW_BYTES) as u128);
    eprintln!(
        "detached_us={detached_us} diff_start_us={diff_start_us} diff_done_us={diff_done_us}"
    );
    assert!(begin <= detached_us && detached_us <= half);
    assert!(half <= diff_start_us && diff_start_us <= diff_done_us && diff_done_us <= end);
    assert!(end <= eof && eof <= marker);
    assert!(client.command(&ask("flood")).is_err());
    drop(client);
    server.shutdown()?;
    let db = History::read_only(&store)?;
    assert_eq!(Some(WireU64(db.event_head("chat-1")?)), cursor.after);
    assert_eq!(
        db.chat_context("chat-1")?,
        [("flood 中文\n--test".into(), "有效回答".into())]
    );
    Ok(())
}
