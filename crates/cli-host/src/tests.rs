use super::*;

#[test]
fn draining_backlog_does_not_publish_new_writes_or_skip_evictions() -> io::Result<()> {
    let (capture, terminal) = terminal();
    let mut reader = terminal.subscribe(0)?;
    let now = Instant::now();
    capture.push(&vec![b'x'; FRAME_BYTES * 2 + 7])?;
    assert_eq!(
        reader.poll_at(now)?.expect("published").bytes.len(),
        FRAME_BYTES
    );
    capture.push(b"not yet")?;
    assert_eq!(
        reader.drain_published()?.expect("backlog").bytes.len(),
        FRAME_BYTES
    );
    assert_eq!(reader.drain_published()?.expect("tail").bytes, b"xxxxxxx");
    assert!(reader.drain_published()?.is_none());
    assert!(reader.poll_at(now + Duration::from_millis(32))?.is_none());
    assert_eq!(
        reader.poll_at(now + FRAME_INTERVAL)?.expect("next").bytes,
        b"not yet"
    );
    capture.push(&vec![b'y'; RETAINED_BYTES + 10])?;
    assert!(reader.drain_published()?.is_none());
    assert_eq!(
        reader
            .poll_at(now + FRAME_INTERVAL * 2)?
            .expect("gap")
            .dropped,
        10
    );
    Ok(())
}

#[test]
fn line_pages_resume_only_on_boundaries_and_never_expose_a_torn_line() -> io::Result<()> {
    let (capture, view) = terminal();
    assert!(capture.line("a\nb").is_err());
    assert!(capture.line(&"a".repeat(4097)).is_err());
    let line = "文".repeat(1365);
    for _ in 0..1221 {
        capture.line(&line)?;
    }
    let start = view.end()? - RETAINED_BYTES as u64;
    let page = view.lines(0)?;
    assert_eq!(page.dropped, 4096);
    assert_eq!(page.bytes, format!("{line}\n").repeat(4).as_bytes());
    assert_eq!(view.lines(start)?.bytes, page.bytes);
    assert!(view.lines(page.next - 2).is_err());
    assert!(view.lines(view.end()? + 1).is_err());
    assert_eq!(view.lines(page.next)?.next, page.next + 16384);
    Ok(())
}

#[test]
fn batches_at_33_ms_and_reconnects_by_bytes() -> io::Result<()> {
    let (capture, view) = terminal();
    let mut first = view.subscribe(0)?;
    let start = Instant::now();
    assert!(first.poll_at(start)?.is_none());
    capture.push(b"start")?;
    let offset = first.poll_at(start)?.expect("first").next;
    for piece in "\x1b[32m中文\x1b[0m".as_bytes().chunks(2) {
        capture.push(piece)?;
    }
    assert!(first.poll_at(start + Duration::from_millis(32))?.is_none());
    let frame = first
        .poll_at(start + Duration::from_millis(33))?
        .expect("coalesced");
    assert_eq!(frame.bytes, "\x1b[32m中文\x1b[0m".as_bytes());
    assert_eq!(frame.marker(), None);
    assert_eq!(frame.next, view.end()?);
    drop(first);
    assert!(view.subscribe(view.end()? + 1).is_err());
    assert_eq!(
        view.subscribe(offset)?.poll()?.expect("replay").bytes,
        frame.bytes
    );
    assert!(view.subscribe(frame.next)?.poll()?.is_none());
    Ok(())
}

#[test]
fn exact_limit_then_wrapped_tail_is_bounded_and_byte_exact() -> io::Result<()> {
    let (capture, view) = terminal();
    let mut slow = view.subscribe(0)?;
    let payload = (0..5_000_000).map(|i| (i % 251) as u8).collect::<Vec<_>>();
    for bytes in payload.chunks(8191) {
        capture.push(bytes)?;
    }
    let mut now = Instant::now();
    let first = slow.poll_at(now)?.expect("exact limit");
    assert_eq!(first.dropped, 0);
    assert_eq!(first.bytes, payload[..FRAME_BYTES]);
    let extra = FRAME_BYTES + 7;
    capture.push(&payload[..extra])?;
    let mut late = view.subscribe(0)?;
    let gap = late.poll_at(now)?.expect("truncated");
    assert_eq!(gap.dropped, extra as u64);
    assert_eq!(gap.marker(), Some("… 终端输出已截断 …"));
    let mut pos = extra;
    while pos < payload.len() + extra {
        now += FRAME_INTERVAL;
        let frame = slow.poll_at(now)?.expect("tail");
        assert_eq!(frame.dropped, if pos == extra { 7 } else { 0 });
        assert_eq!(frame.marker().is_some(), pos == extra);
        assert!(frame.bytes.len() <= FRAME_BYTES);
        for byte in frame.bytes {
            assert_eq!(byte, payload[pos % payload.len()]);
            pos += 1;
        }
        assert_eq!(frame.next, pos as u64);
    }
    assert!(slow.poll_at(now + FRAME_INTERVAL)?.is_none());
    let ring = capture.0.lock().expect("ring");
    assert_eq!(ring.bytes.len(), 5_000_000);
    assert_eq!(ring.bytes.capacity(), 5_000_000);
    Ok(())
}

#[test]
fn single_oversized_write_and_repeated_overrun_keep_newest_tail() -> io::Result<()> {
    let (capture, view) = terminal();
    let mut reader = view.subscribe(0)?;
    let mut now = Instant::now();
    let mut offset = 0;
    for byte in 1..=3 {
        capture.push(&vec![byte; RETAINED_BYTES + 11])?;
        let frame = reader.poll_at(now)?.expect("gap");
        assert_eq!(frame.dropped, view.end()? - RETAINED_BYTES as u64 - offset);
        assert!(frame.marker().is_some());
        assert_eq!(frame.bytes, vec![byte; FRAME_BYTES]);
        offset = frame.next;
        now += FRAME_INTERVAL;
    }
    Ok(())
}

#[cfg(any(unix, windows))]
#[test]
fn cancel_and_expiry_prevent_launch() -> io::Result<()> {
    let before = Instant::now();
    let (capture, view) = terminal();
    assert_eq!(capture.run("unused", before, || false)?, Exit::TimedOut);
    assert_eq!(view.end()?, 0);
    let (capture, view) = terminal();
    assert_eq!(
        capture.run("unused", before + Duration::from_secs(1), || true)?,
        Exit::Cancelled
    );
    assert_eq!(view.end()?, 0);
    Ok(())
}
