//! Verify newest-first history against the daemon's oldest-first, sanitized export.
//! Only turn numbers spill to disk. Raw history bodies never enter the formatter.
use super::{
    Action, Command, ExportFormat, HistoryPage, HistoryQuery, LocalHistoryClient, LocalIpcError,
    Path, Reply, Result, display, history_page, next_cursor,
};
use serde_json::Value;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufWriter, Read, Seek, SeekFrom, Write},
    time::{SystemTime, UNIX_EPOCH},
};

const PAGE_SIZE: u32 = 20;

pub(super) fn parse<'a>(session: &'a str, args: &[&'a str]) -> Option<Action<'a>> {
    if session.trim().is_empty() || session.chars().any(char::is_control) {
        return None;
    }
    let mut format = None;
    let mut output = None;
    let mut flags = args.iter().copied();
    while let Some(flag) = flags.next() {
        match flag {
            "--format" if format.is_none() => {
                format = Some(match flags.next()? {
                    "markdown" => ExportFormat::Markdown,
                    "json" => ExportFormat::Json,
                    _ => return None,
                });
            }
            "--output" if output.is_none() => {
                let name = flags.next()?;
                let path = Path::new(name);
                if name.trim().is_empty()
                    || name.starts_with('-')
                    || name.chars().any(char::is_control)
                    || name.ends_with(['/', '\\'])
                    || path.file_name()?.to_str()? != name.rsplit(['/', '\\']).next()?
                    || !valid_path(path)
                {
                    return None;
                }
                output = Some(path);
            }
            _ => return None,
        }
    }
    Some(Action::Export {
        session,
        format: format.unwrap_or(ExportFormat::Markdown),
        output,
    })
}

fn valid_path(path: &Path) -> bool {
    if !cfg!(windows) {
        return true;
    }
    path.components().all(|component| {
        use std::path::{Component, Prefix};
        let name = match component {
            Component::Normal(value) => value.to_string_lossy(),
            Component::Prefix(p) => return matches!(p.kind(), Prefix::Disk(_) | Prefix::UNC(..)),
            _ => return true,
        };
        let base = name
            .split('.')
            .next()
            .unwrap_or_default()
            .trim_end()
            .to_ascii_uppercase();
        !name.contains(['<', '>', ':', '"', '|', '?', '*'])
            && !name.ends_with([' ', '.'])
            && !matches!(
                base.as_str(),
                "CON" | "NUL" | "PRN" | "AUX" | "CONIN$" | "CONOUT$"
            )
            && !matches!(
                base.strip_prefix("COM")
                    .or_else(|| base.strip_prefix("LPT")),
                Some("1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³")
            )
    })
}

// Create exclusively in the destination directory. Close before publishing on Windows.
fn temporary(
    directory: &Path,
    publish: Option<&Path>,
    write: impl FnOnce(&mut File) -> Result<()>,
) -> Result<()> {
    let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let path = directory.join(format!(".flint-{}-{nonce}.tmp", std::process::id()));
    let mut options = OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&path)?;
    let result = write(&mut file);
    drop(file);
    let result = match (result, publish) {
        (Ok(()), Some(target)) => match fs::rename(&path, target) {
            Ok(()) => return Ok(()),
            Err(error) => Err(error.into()),
        },
        (result, _) => result,
    };
    fs::remove_file(path)?;
    result
}

fn destination(
    output: Option<&Path>,
    stdout: &mut dyn Write,
    render: impl FnOnce(&mut dyn Write) -> Result<()>,
) -> Result<()> {
    let Some(target) = output else {
        render(stdout)?;
        return Ok(stdout.flush()?);
    };
    match target.symlink_metadata() {
        Ok(meta) if !meta.is_file() => return Err("输出路径必须是普通文件".into()),
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    let parent = target.parent().ok_or("无效的输出路径")?;
    temporary(parent, Some(target), |file| {
        let mut out = BufWriter::new(file);
        render(&mut out)?;
        out.flush()?;
        out.get_ref().sync_all()?;
        Ok(())
    })
}

// A cursor is exclusive. Validate the entire page before trusting its last number.
fn numbers(query: &HistoryQuery, page: HistoryPage) -> Result<(Vec<u32>, Option<u32>)> {
    if page.session_id != query.session_id || page.turns.len() > query.limit as usize {
        return Err(LocalIpcError::InvalidFrame.into());
    }
    let mut previous = query.before;
    let mut ids = Vec::with_capacity(page.turns.len());
    for turn in page.turns {
        previous = Some(next_cursor(previous, turn.number)?);
        ids.push(turn.number);
    }
    if let Some(next) = page.next_before
        && ids.last() != Some(&next)
    {
        return Err(LocalIpcError::InvalidFrame.into());
    }
    Ok((ids, page.next_before))
}

fn chronological<C>(
    client: &mut C,
    session: &str,
    through: u32,
    mut fetch: impl FnMut(&mut C, &HistoryQuery) -> Result<HistoryPage>,
    mut emit: impl FnMut(&mut C, u32) -> Result<()>,
) -> Result<()> {
    let mut query = HistoryQuery {
        session_id: session.into(),
        before: None,
        limit: PAGE_SIZE,
    };
    let (ids, next) = numbers(&query, fetch(client, &query)?)?;
    // The session may have changed between opening the export and reading history.
    if ids.first().copied().unwrap_or(0) != through {
        return Err(LocalIpcError::InvalidFrame.into());
    }
    if next.is_none() {
        for id in ids.into_iter().rev() {
            emit(client, id)?;
        }
        return Ok(());
    }

    // Fixed-width reverse index, four bytes per turn, independent of transcript size.
    temporary(&std::env::temp_dir(), None, |file| {
        let mut writer = BufWriter::new(&mut *file);
        let mut page = (ids, next);
        loop {
            for id in page.0 {
                writer.write_all(&id.to_le_bytes())?;
            }
            query.before = page.1;
            if query.before.is_none() {
                break;
            }
            page = numbers(&query, fetch(client, &query)?)?;
        }
        writer.flush()?;
        drop(writer);
        let mut end = file.stream_position()?;
        let mut buffer = [0; 4096];
        while end != 0 {
            let size = end.min(buffer.len() as u64) as usize;
            end -= size as u64;
            file.seek(SeekFrom::Start(end))?;
            file.read_exact(&mut buffer[..size])?;
            for &bytes in buffer[..size].as_chunks::<4>().0.iter().rev() {
                emit(client, u32::from_le_bytes(bytes))?;
            }
        }
        Ok(())
    })
}

fn block(out: &mut dyn Write, value: &Value) -> Result<()> {
    for line in value
        .as_str()
        .ok_or(LocalIpcError::InvalidFrame)?
        .split('\n')
    {
        writeln!(out, "    {line}")?;
    }
    writeln!(out)?;
    Ok(())
}

fn header(out: &mut dyn Write, format: ExportFormat, data: &Value) -> Result<()> {
    match format {
        ExportFormat::Json => {
            write!(
                out,
                "{{\"session_id\":{},\"title\":{},\"usage\":{},\"turns\":[",
                data["session_id"], data["title"], data["usage"]
            )?;
        }
        ExportFormat::Markdown => {
            writeln!(out, "# Flint\n")?;
            block(out, &data["title"])?;
            writeln!(out, "## 用量\n\n    {}\n", data["usage"])?;
        }
    }
    Ok(())
}

fn turn(out: &mut dyn Write, format: ExportFormat, data: &Value, first: bool) -> Result<()> {
    match format {
        ExportFormat::Json => {
            if !first {
                out.write_all(b",")?;
            }
            serde_json::to_writer(out, data)?;
        }
        ExportFormat::Markdown => {
            writeln!(out, "## 第 {} 轮\n\n### 用户\n", data["turn_no"])?;
            block(out, &data["user"])?;
            for tool in data["tools"]
                .as_array()
                .ok_or(LocalIpcError::InvalidFrame)?
            {
                writeln!(out, "### 工具\n")?;
                block(out, &tool["summary"])?;
            }
            writeln!(out, "### 助手\n")?;
            block(out, &data["assistant"])?;
        }
    }
    Ok(())
}

// Each daemon fragment contains one turn, except the empty session. Keep its
// configured-value masking and idle/snapshot checks, then scrub again locally.
fn render<C>(
    client: &mut C,
    session: &str,
    format: ExportFormat,
    out: &mut dyn Write,
    fetch: impl FnMut(&mut C, &HistoryQuery) -> Result<HistoryPage>,
    mut request: impl FnMut(&mut C, Command) -> Result<Reply>,
) -> Result<()> {
    let Reply::Exported {
        mut content,
        next_after,
        through,
    } = request(
        client,
        Command::ExportSession {
            session_id: session.into(),
            format: ExportFormat::Json,
        },
    )?
    else {
        return Err(LocalIpcError::InvalidFrame.into());
    };
    if next_after.is_some() {
        content.push_str("]}");
    }
    let mut data: Value = serde_json::from_str(&content)?;
    drop(content);
    if data["session_id"] != session || !data["title"].is_string() || !data["usage"].is_object() {
        return Err(LocalIpcError::InvalidFrame.into());
    }
    let turns = data["turns"]
        .as_array_mut()
        .ok_or(LocalIpcError::InvalidFrame)?;
    if turns.len() != usize::from(through != 0) {
        return Err(LocalIpcError::InvalidFrame.into());
    }
    let first = turns.pop();
    display::redact_export(&mut data);
    let mut after = 0;
    let mut initial = first.map(|item| (item, next_after));
    chronological(client, session, through, fetch, |client, number| {
        let (mut item, next) = if let Some(start) = initial.take() {
            start
        } else {
            let Reply::Exported {
                content,
                next_after,
                through: end,
            } = request(
                client,
                Command::ContinueExport {
                    session_id: session.into(),
                    format: ExportFormat::Json,
                    after,
                    through,
                },
            )?
            else {
                return Err(LocalIpcError::InvalidFrame.into());
            };
            if end != through {
                return Err(LocalIpcError::InvalidFrame.into());
            }
            let fragment = content
                .trim()
                .strip_prefix(',')
                .ok_or(LocalIpcError::InvalidFrame)?;
            let body = if next_after.is_none() {
                fragment
                    .strip_suffix("]}")
                    .ok_or(LocalIpcError::InvalidFrame)?
            } else {
                fragment
            };
            (serde_json::from_str(body)?, next_after)
        };
        if number <= after
            || number > through
            || item["turn_no"] != number
            || next != (number < through).then_some(number)
        {
            return Err(LocalIpcError::InvalidFrame.into());
        }
        if after == 0 {
            header(out, format, &data)?;
        }
        display::redact_export(&mut item);
        turn(out, format, &item, after == 0)?;
        after = number;
        Ok(())
    })?;
    if after != through || (through == 0 && next_after.is_some()) {
        return Err(LocalIpcError::InvalidFrame.into());
    }
    if after == 0 {
        header(out, format, &data)?;
    }
    if matches!(format, ExportFormat::Json) {
        out.write_all(b"]}\n")?;
    }
    Ok(())
}

pub(super) fn run(
    client: &mut LocalHistoryClient,
    session: &str,
    format: ExportFormat,
    output: Option<&Path>,
    out: &mut dyn Write,
) -> Result<()> {
    destination(output, out, |writer| {
        render(
            client,
            session,
            format,
            writer,
            history_page,
            |client, command| Ok(client.command(&command)?),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use flint_protocol::HistoryTurn;
    use serde_json::json;

    fn page(ids: &[u32], next_before: Option<u32>) -> HistoryPage {
        HistoryPage {
            session_id: "chat-1".into(),
            turns: ids
                .iter()
                .map(|&number| HistoryTurn {
                    number,
                    user_text: String::new(),
                    assistant_text: String::new(),
                    ask_state: None,
                    task_id: None,
                    turn_id: None,
                    artifacts: vec![],
                })
                .collect(),
            next_before,
        }
    }

    #[test]
    fn index_reverses_sparse_pages_and_rejects_stalls_or_repeated_turns() -> Result<()> {
        let mut output = vec![];
        chronological(
            &mut (),
            "chat-1",
            15,
            |_, query| {
                assert_eq!(query.limit, PAGE_SIZE);
                Ok(match query.before {
                    None => page(&[15, 12], Some(12)),
                    Some(12) => page(&[10, 7], Some(7)),
                    Some(7) => page(&[3], None),
                    _ => panic!("invalid history cursor"),
                })
            },
            |_, id| {
                output.push(id);
                Ok(())
            },
        )?;
        assert_eq!(output, [3, 7, 10, 12, 15]);

        let mut wrong = page(&[1], None);
        wrong.session_id = "chat-2".into();
        for bad in [
            page(&[2], Some(2)),
            page(&[1], Some(2)),
            page(&[1], Some(0)),
            page(&[3], Some(3)),
            page(&[], Some(1)),
            page(&[1, 1], None),
            page(&[0], None),
            page(&[2, 1], None),
            page(&[1, 2], None),
            wrong,
        ] {
            let mut pages = [page(&[5, 2], Some(2)), bad].into_iter();
            let error = chronological(
                &mut (),
                "chat-1",
                5,
                |_, _| Ok(pages.next().expect("cycle must stop")),
                |_, _| panic!("malformed page must not produce output"),
            )
            .expect_err("invalid cursor");
            assert!(matches!(
                error.downcast_ref::<LocalIpcError>(),
                Some(LocalIpcError::InvalidFrame)
            ));
        }
        Ok(())
    }

    #[test]
    fn field_masking_covers_nested_tools_multiline_text_and_long_digests() {
        let mut data = json!({
            "title":concat!("AuTh", "OrIzAtIoN"),
            "user":concat!("BE", "AR", "ER", " "),
            "assistant":concat!("pri", "vate ", "key", "\n", "hidden line"),
            "tools":[{"summary":concat!("api", "_ke", "y")}],
            "ordinary":"first\n    second",
            "digest":"a".repeat(64)
        });
        display::redact_export(&mut data);
        for field in ["title", "user", "assistant"] {
            assert!(data[field] == "[redacted]");
        }
        assert!(data["tools"][0]["summary"] == "[redacted]");
        assert!(data["ordinary"] == "first\n    second");
        assert!(data["digest"] == "aaaaaaaa");
    }

    #[test]
    fn export_detects_snapshot_drift_before_writing_a_header() -> Result<()> {
        let mut stdout = Vec::new();
        let result = render(
            &mut (),
            "chat-1",
            ExportFormat::Json,
            &mut stdout,
            |_, _| Ok(page(&[3, 2, 1], None)),
            |_, request| {
                if !matches!(request, Command::ExportSession { .. }) {
                    return Err(LocalIpcError::InvalidFrame.into());
                }
                let mut content = json!({
                    "session_id":"chat-1","title":"test","usage":{}
                })
                .to_string();
                content.pop();
                content.push_str(
                    r#","turns":[{"turn_no":1,"user":"one","assistant":"two","tools":[]}"#,
                );
                Ok(Reply::Exported {
                    content,
                    next_after: Some(1),
                    through: 2,
                })
            },
        );
        assert!(result.is_err());
        assert!(stdout.is_empty());
        Ok(())
    }

    #[test]
    fn export_masks_isolated_markers_without_losing_ordinary_words() {
        let sentence = concat!("ba", "sic example in Slov", "ak", "ia");
        let mut data = json!([
            sentence,
            concat!("gh", "u_"),
            concat!("gh", "r_"),
            concat!("gh", "o_"),
            concat!("a", "sia", "_")
        ]);
        display::redact_export(&mut data);
        let mut lines = json!([
            concat!("ordinary\n", "ak", "ia"),
            concat!("gh", "\u{2}", "u_"),
            concat!("ordinary\n", "bea", "rer", "\t")
        ]);
        display::redact_export(&mut lines);
        assert!(
            lines
                .as_array()
                .expect("fields")
                .iter()
                .all(|field| field == "[redacted]")
        );
        assert!(data[0] == sentence);
        for i in 1..5 {
            assert!(data[i] == "[redacted]");
        }
    }

    #[test]
    fn failed_export_keeps_destination_and_removes_partial_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let target = dir.path().join("saved.json");
        fs::write(&target, "previous")?;
        let mut stdout = Vec::new();
        let result = destination(Some(&target), &mut stdout, |file| {
            file.write_all(b"partial")?;
            Err(LocalIpcError::InvalidFrame.into())
        });
        assert!(result.is_err());
        assert!(stdout.is_empty());
        assert!(fs::read(&target)? == b"previous");
        assert_eq!(fs::read_dir(dir.path())?.count(), 1);
        assert!(destination(Some(dir.path()), &mut stdout, |_| panic!("directory")).is_err());
        Ok(())
    }
}
