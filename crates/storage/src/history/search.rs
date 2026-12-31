//! Desktop-only index. The upper 32 rowid bits identify the chat, the lower
//! 32 bits the turn (zero for its title). Only MATCH candidates join the catalog.
use super::{History, HistoryError, Result};
use flint_protocol::SearchHit;
use rusqlite::{Connection, Transaction, functions::FunctionFlags, params};

const BREAK: char = '\u{200b}';

// unicode61 groups consecutive Han characters into one word. Insert a tokenizer
// separator at Han boundaries, preserving Latin words, whitespace and punctuation.
fn tokenize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev = false;
    for c in text.chars() {
        let han = matches!(c as u32, 0x3400..=0x4dbf | 0x4e00..=0x9fff | 0xf900..=0xfaff | 0x20000..=0x323af);
        if (han || prev) && !out.is_empty() {
            out.push(BREAK);
        }
        out.push(if matches!(c, '\0' | '\x02' | '\x03' | BREAK) {
            ' '
        } else {
            c
        });
        prev = han;
    }
    out
}

pub(super) fn register(db: &Connection) -> Result<()> {
    db.create_scalar_function(
        "flint_words",
        1,
        FunctionFlags::SQLITE_UTF8
            | FunctionFlags::SQLITE_DETERMINISTIC
            | FunctionFlags::SQLITE_INNOCUOUS,
        |ctx| Ok(tokenize(ctx.get_raw(0).as_str()?)),
    )?;
    Ok(())
}

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    if tx.table_exists(None, "desktop_fts")? {
        return Ok(());
    }
    tx.execute_batch(
        "CREATE VIRTUAL TABLE desktop_fts USING fts5(body, tokenize='unicode61');
         INSERT INTO desktop_fts(rowid,body)
            SELECT id << 32,flint_words(title) FROM desktop_sessions;
         INSERT INTO desktop_fts(rowid,body)
            SELECT (s.id << 32) | t.turn_no,flint_words(t.user_text || char(10) || t.assistant_text)
            FROM desktop_sessions s JOIN turns t ON t.session_id='chat-'||s.id;
         CREATE TRIGGER desktop_index_title AFTER INSERT ON desktop_sessions BEGIN
            INSERT INTO desktop_fts(rowid,body) VALUES(NEW.id << 32,flint_words(NEW.title));
         END;
         CREATE TRIGGER desktop_retitle AFTER UPDATE OF title ON desktop_sessions WHEN OLD.title<>NEW.title BEGIN
            UPDATE desktop_fts SET body=flint_words(NEW.title) WHERE rowid=NEW.id << 32;
         END;
         CREATE TRIGGER desktop_unindex AFTER DELETE ON desktop_sessions BEGIN
            DELETE FROM desktop_fts WHERE rowid BETWEEN OLD.id << 32 AND ((OLD.id << 32) | 4294967295);
         END;
         CREATE TRIGGER desktop_index_turn AFTER INSERT ON turns WHEN NEW.session_id GLOB 'chat-*' BEGIN
            INSERT INTO desktop_fts(rowid,body)
            SELECT (id << 32) | NEW.turn_no,flint_words(NEW.user_text || char(10) || NEW.assistant_text)
            FROM desktop_sessions WHERE id=cast(substr(NEW.session_id,6) AS INTEGER) AND NEW.session_id='chat-'||id;
         END;
         CREATE TRIGGER desktop_answer AFTER UPDATE OF user_text,assistant_text ON turns WHEN NEW.session_id GLOB 'chat-*' BEGIN
            UPDATE desktop_fts SET body=flint_words(NEW.user_text || char(10) || NEW.assistant_text)
            WHERE rowid=((cast(substr(NEW.session_id,6) AS INTEGER) << 32) | NEW.turn_no)
              AND NEW.session_id='chat-'||cast(substr(NEW.session_id,6) AS INTEGER);
         END;")?;
    Ok(())
}

// SQLite bounds snippet tokens, but a single identifier can span megabytes.
fn excerpt(text: &str) -> String {
    let clean = text.replace(BREAK, "");
    let (before, rest) = clean.split_once('\x02').unwrap_or(("", &clean));
    let start = before.char_indices().rev().nth(79).map_or(0, |(i, _)| i);
    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    out.push_str(&before[start..]);
    if !before.is_empty() || clean.starts_with('\x02') {
        out.push('\x02');
    }
    if let Some((end, _)) = rest.char_indices().nth(180) {
        out.push_str(&rest[..end]);
        if out.rfind('\x02') > out.rfind('\x03') {
            out.push('\x03');
        }
        out.push('…');
    } else {
        out.push_str(rest);
    }
    out
}

impl History {
    pub fn search_history(
        &self,
        query: &str,
        workspace_id: Option<u32>,
        limit: u32,
    ) -> Result<Vec<SearchHit>> {
        if !(1..=100).contains(&limit)
            || query.len() > 256
            || query.contains('\0')
            || !query.chars().any(char::is_alphanumeric)
        {
            return Err(HistoryError::Invalid("invalid desktop search"));
        }
        // Treat input as a literal phrase, including FTS operators and quotes.
        let phrase = format!("\"{}\"*", tokenize(query.trim()).replace('"', "\"\""));
        let mut statement=self.db.prepare_cached(
            "SELECT s.id,s.title,desktop_fts.rowid & 4294967295,
                snippet(desktop_fts,0,char(2),char(3),'…',28)
             FROM desktop_fts JOIN desktop_sessions s ON s.id=((desktop_fts.rowid >> 32) & 4294967295)
             WHERE desktop_fts MATCH ?1 AND (?2 IS NULL OR s.workspace_id=?2)
             ORDER BY rank LIMIT ?3")?;
        let rows = statement.query_map(params![phrase, workspace_id, limit], |row| {
            Ok(SearchHit {
                session_id: format!("chat-{}", row.get::<_, u32>(0)?),
                title: row.get(1)?,
                turn_no: row.get(2)?,
                snippet: excerpt(&row.get::<_, String>(3)?),
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn legacy_backfill_and_incremental_chinese_search_are_scoped_and_atomic() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut db = History::open(temp.path())?;
        let batch = db.begin()?;
        batch.add_turn("chat-1", 1, "旧项目标题", "正文包含连续中文检索示例")?;
        batch.commit()?;
        db.db.execute_batch("CREATE TABLE desktop_sessions(id INTEGER PRIMARY KEY) STRICT; INSERT INTO desktop_sessions VALUES (1)")?;
        db.init_desktop()?;
        db.init_desktop()?;
        let hits = db.search_history("中文检", None, 10)?;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].turn_no, 1);
        assert!(
            hits[0].snippet.contains("\x02中文检\x03"),
            "{}",
            hits[0].snippet
        );
        let ws = db.add_workspace("local", "project")?.workspace_id;
        db.create_chat_in(Some(ws))?;
        db.rename_session(2, "中文项目")?;
        let batch = db.begin()?;
        batch.add_turn("chat-2", 1, "重启问题", "")?;
        batch.commit()?;
        let titles = db.search_history("中", Some(ws), 10)?;
        assert_eq!(titles.len(), 1);
        assert_eq!(titles[0].turn_no, 0);
        assert_eq!(titles[0].session_id, "chat-2");
        db.rename_session(2, "新标题")?;
        assert!(db.search_history("中文", Some(ws), 10)?.is_empty());
        db.db.execute(
            "UPDATE turns SET assistant_text='答复中文 TestCase' WHERE session_id='chat-2'",
            [],
        )?;
        assert_eq!(db.search_history("test", Some(ws), 10)?.len(), 1);
        assert_eq!(db.search_history("中文", None, 1)?.len(), 1);
        assert_eq!(db.search_history("中文", None, 10)?.len(), 2);
        assert!(db.search_history("中文\" OR \"旧", None, 10)?.is_empty());
        for bad in ["", " ", "*", "abc\0"] {
            assert!(db.search_history(bad, None, 1).is_err());
        }
        assert!(db.search_history("中", None, 101).is_err());
        db.delete_session(2)?;
        drop(db);
        let db = History::open(temp.path())?;
        db.init_desktop()?;
        assert_eq!(db.search_history("中文", None, 10)?.len(), 1);
        assert_eq!(
            db.db
                .query_row("SELECT count(*) FROM desktop_fts", [], |r| r
                    .get::<_, u32>(0))?,
            2
        );
        Ok(())
    }

    #[test]
    fn indexed_lookup_in_a_multi_session_catalog() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut db = History::open(temp.path())?;
        db.init_desktop()?;
        for _ in 0..20 {
            db.create_chat()?;
        }
        let batch = db.begin()?;
        for i in 1..=20 {
            for n in 1..=100 {
                let answer = if n == 75 {
                    "此轮命中特定标记"
                } else {
                    "本轮仅包含常规文字"
                };
                batch.add_turn(&format!("chat-{i}"), n, "普通问题", answer)?;
            }
        }
        batch.commit()?;
        let mut samples = Vec::new();
        for _ in 0..25 {
            let start = std::time::Instant::now();
            let hits = db.search_history("特定标记", None, 20)?;
            samples.push(start.elapsed().as_micros());
            assert_eq!(hits.len(), 20);
            assert!(hits.iter().all(|h| h.turn_no == 75));
        }
        eprintln!("FTS5 20 chats x 100 short turns, 20 hits, query microseconds {samples:?}");
        Ok(())
    }
}
