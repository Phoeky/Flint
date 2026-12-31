//! Per-file turn changes. Only a live native effect can publish its postimage.
use super::{
    Artifact, ArtifactKind, History, HistoryError, Result, StoredBytes, WriteBatch, decode_body,
};
use rusqlite::{OptionalExtension, params};
use std::io::Read;

pub struct BeforeImage {
    pub path: String,
    pub content: Option<Vec<u8>>,
    pub read_only: bool,
}

pub struct PendingChange {
    session: String,
    number: u32,
    path: String,
    original: String,
    diff: Artifact,
}

pub struct ChangeRow {
    pub turn_id: String,
    pub number: u32,
    pub path: String,
    pub diff: Artifact,
    pub undone: bool,
    /// Only the first row of each complete turn carries its recorded checkout.
    pub worktree: Option<super::WorktreeRecord>,
}

pub struct UndoFile {
    pub path: String,
    pub original: String,
    pub expected: Option<[u8; 32]>,
}

impl History {
    pub fn before_image(&self, session: &str, turn: &str, id: &str) -> Result<BeforeImage> {
        let mut snapshot = self
            .snapshot(id)?
            .filter(|s| s.session_id == session && s.turn_id == turn && s.files.len() == 1)
            .ok_or(HistoryError::Invalid("missing native snapshot"))?;
        let file = snapshot.files.remove(0);
        let content = match file.content {
            StoredBytes::Inline(bytes) => bytes,
            StoredBytes::External { hash, bytes } => {
                if bytes > 16 * 1024 * 1024 {
                    return Err(HistoryError::Invalid("snapshot exceeds edit limit"));
                }
                let mut data = Vec::with_capacity(bytes as usize);
                self.blobs
                    .open_verified(hash)?
                    .take(bytes + 1)
                    .read_to_end(&mut data)?;
                if data.len() as u64 != bytes {
                    return Err(HistoryError::Invalid("wrong snapshot length"));
                }
                data
            }
        };
        Ok(BeforeImage {
            path: file.path,
            content: file.existed.then_some(content),
            read_only: file.read_only,
        })
    }

    pub fn prepare_change(
        &self,
        snapshot: &str,
        path: &str,
        before: Option<[u8; 32]>,
        after: Option<&[u8]>,
    ) -> Result<Option<PendingChange>> {
        // Headless code jobs use their own journal. Desktop mode is determined by
        // a matching streamed request, never by a caller-supplied session prefix.
        if self.schema_version < 11 || !self.db.table_exists(None, "desktop_changes")? {
            return Ok(None);
        }
        let mut query = self.db.prepare_cached(
            "SELECT s.session_id,s.turn_id,r.turn_no,c.original,c.expected,f.path
            FROM snapshots s JOIN snapshot_files f USING(snapshot_id)
            JOIN ask_requests r ON r.session_id=s.session_id AND r.stream_turn=s.turn_id AND r.stream_task=s.task_id
            LEFT JOIN desktop_changes c ON c.session_id=s.session_id AND c.turn_no=r.turn_no AND c.path=?2
            WHERE s.snapshot_id=?1 AND r.state='streaming'")?;
        let mut rows = query.query(params![snapshot, path])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        let session: String = row.get(0)?;
        let turn: String = row.get(1)?;
        let number = row.get(2)?;
        let original: Option<String> = row.get(3)?;
        if original.is_some() && row.get::<_, Option<[u8; 32]>>(4)? != before {
            return Err(HistoryError::Invalid("file changed between tool calls"));
        }
        let original = original.unwrap_or_else(|| snapshot.to_owned());
        let baseline = self.before_image(&session, &turn, &original)?;
        if baseline.path != row.get::<_, String>(5)? {
            return Err(HistoryError::Invalid("snapshot target changed"));
        }
        let diff = unified_diff(path, baseline.content.as_deref(), after);
        let body = self.blobs.put_text([Ok(diff)])?;
        Ok(Some(PendingChange {
            session,
            number,
            path: path.to_owned(),
            original,
            diff: Artifact {
                call_id: format!("diff-{snapshot}"),
                kind: ArtifactKind::Diff,
                body,
            },
        }))
    }

    /// Only the current journal heads. The hunk headers fit in the bounded
    /// preview for normal paths, so a model review never opens the diff Blobs.
    pub fn turn_diffs(
        &self,
        session: &str,
        number: u32,
    ) -> Result<Vec<(String, super::StoredText)>> {
        let mut query = self.db.prepare_cached(
            "SELECT c.path,a.byte_len,a.inline_text,a.blob_hash,a.preview
             FROM desktop_changes c LEFT JOIN artifacts a ON a.session_id=c.session_id
              AND a.turn_no=c.turn_no AND a.call_id=c.diff_id AND a.kind='diff'
             WHERE c.session_id=?1 AND c.turn_no=?2 ORDER BY c.path LIMIT 33",
        )?;
        let mut rows = query.query(params![session, number])?;
        let mut files = Vec::new();
        while let Some(row) = rows.next()? {
            if files.len() >= 32 {
                return Err(HistoryError::Invalid("too many changes per turn"));
            }
            files.push((row.get(0)?, decode_body(row, 1)?));
        }
        Ok(files)
    }

    /// Return whole turns, newest first. One desktop turn admits at most 32 calls.
    pub fn changes(
        &self,
        session: &str,
        before: Option<u32>,
    ) -> Result<(Vec<ChangeRow>, Option<u32>)> {
        let mut stmt = self.db.prepare_cached(
            "SELECT r.stream_turn,c.turn_no,c.path,c.diff_id,COALESCE(u.completed,0),
            a.byte_len,a.inline_text,a.blob_hash,a.preview,w.repository,w.checkout,w.branch,w.base_commit
            FROM desktop_changes c
            JOIN ask_requests r USING(session_id,turn_no) LEFT JOIN desktop_undo u USING(session_id,turn_no)
            LEFT JOIN desktop_worktrees w USING(session_id,turn_no)
            JOIN artifacts a ON a.session_id=c.session_id AND a.turn_no=c.turn_no AND a.call_id=c.diff_id AND a.kind='diff'
            WHERE c.session_id=?1 AND c.turn_no<?2 ORDER BY c.turn_no DESC,c.path LIMIT 97")?;
        let mut rows = stmt.query(params![session, before.map(i64::from).unwrap_or(i64::MAX)])?;
        let mut result = Vec::new();
        let mut last = None;
        while let Some(row) = rows.next()? {
            let number = row.get(1)?;
            if result.len() >= 64 && last != Some(number) {
                return Ok((result, last));
            }
            if result.len() == 96 {
                return Err(HistoryError::PageBudget);
            }
            let worktree = if last != Some(number)
                && let Some(repository) = row.get(9)?
            {
                Some(super::WorktreeRecord {
                    repository,
                    checkout: row.get(10)?,
                    branch: row.get(11)?,
                    base_commit: row.get(12)?,
                })
            } else {
                None
            };
            last = Some(number);
            result.push(ChangeRow {
                worktree,
                turn_id: row.get(0)?,
                number,
                path: row.get(2)?,
                undone: row.get(4)?,
                diff: Artifact {
                    call_id: row.get(3)?,
                    kind: ArtifactKind::Diff,
                    body: decode_body(row, 5)?,
                },
            });
        }
        Ok((result, None))
    }

    pub fn undo_files(
        &self,
        session: &str,
        turn: &str,
    ) -> Result<(u32, Option<bool>, Vec<UndoFile>)> {
        let (number, state) = self.db.query_row(
            "SELECT r.turn_no,u.completed FROM ask_requests r LEFT JOIN desktop_undo u USING(session_id,turn_no)
             WHERE r.session_id=?1 AND r.stream_turn=?2 AND r.state<>'streaming'
             AND NOT EXISTS(SELECT 1 FROM native_effects WHERE session_id=?1 AND completed_at_ms IS NULL)",
            params![session,turn],
            |row| Ok((row.get::<_,u32>(0)?,row.get::<_,Option<bool>>(1)?)),
        ).optional()?.ok_or(HistoryError::Invalid("turn cannot be reverted"))?;
        let files = self.turn_images(session, number)?;
        if files.is_empty() {
            return Err(HistoryError::Invalid("no reversible turn"));
        }
        Ok((number, state, files))
    }

    pub fn turn_images(&self, session: &str, number: u32) -> Result<Vec<UndoFile>> {
        let mut query = self.db.prepare_cached(
            "SELECT path,original,expected FROM desktop_changes
             WHERE session_id=?1 AND turn_no=?2 ORDER BY path LIMIT 33",
        )?;
        let files = query
            .query_map(params![session, number], |r| {
                Ok(UndoFile {
                    path: r.get(0)?,
                    original: r.get(1)?,
                    expected: r.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if files.len() > 32 {
            return Err(HistoryError::Invalid("too many changes per turn"));
        }
        Ok(files)
    }

    pub fn record_undo(&self, session: &str, number: u32, completed: bool) -> Result<()> {
        let sql = if completed {
            "UPDATE desktop_undo SET completed=1 WHERE session_id=?1 AND turn_no=?2 AND completed=0"
        } else {
            "INSERT INTO desktop_undo(session_id,turn_no,completed) VALUES(?1,?2,0)"
        };
        if self.db.execute(sql, params![session, number])? != 1 {
            return Err(HistoryError::Invalid("undo state changed"));
        }
        Ok(())
    }
}

impl PendingChange {
    pub(super) fn save(
        self,
        batch: &WriteBatch<'_>,
        snapshot: &str,
        expected: Option<[u8; 32]>,
    ) -> Result<()> {
        batch.add_artifact(&self.session, self.number, &self.diff)?;
        batch.transaction()?.execute(
            "INSERT INTO desktop_changes (session_id,turn_no,path,original,latest,expected,diff_id,revisions)
            VALUES (?1,?2,?3,?4,?5,?6,?7,1) ON CONFLICT(session_id,turn_no,path) DO UPDATE SET
            latest=excluded.latest,expected=excluded.expected,diff_id=excluded.diff_id,revisions=revisions+1",
            params![self.session,self.number,self.path,self.original,snapshot,expected,self.diff.call_id],
        )?;
        Ok(())
    }
}

// Single unified hunk with unchanged edges removed. No quadratic line matrix.
fn unified_diff(path: &str, before: Option<&[u8]>, after: Option<&[u8]>) -> String {
    use std::fmt::Write;
    let name = path.replace('\\', "/");
    let old = before.map_or_else(|| "/dev/null".to_owned(), |_| format!("a/{name}"));
    let new = after.map_or_else(|| "/dev/null".to_owned(), |_| format!("b/{name}"));
    let mut diff = format!("--- {old}\n+++ {new}\n");
    let text = |bytes| {
        std::str::from_utf8(bytes)
            .ok()
            .filter(|s| !s.contains('\0'))
    };
    let (Some(left), Some(right)) = (
        text(before.unwrap_or_default()),
        text(after.unwrap_or_default()),
    ) else {
        diff.push_str("Binary files differ\n");
        return diff;
    };
    let lines = |s: &str| s.split_inclusive('\n').count();
    let prefix = left
        .split_inclusive('\n')
        .zip(right.split_inclusive('\n'))
        .take_while(|(a, b)| a == b)
        .map(|(s, _)| s.len())
        .sum::<usize>();
    let offset = lines(&left[..prefix]);
    let (left, right) = (&left[prefix..], &right[prefix..]);
    let suffix = left
        .split_inclusive('\n')
        .rev()
        .zip(right.split_inclusive('\n').rev())
        .take_while(|(a, b)| a == b)
        .map(|(s, _)| s.len())
        .sum::<usize>();
    let (left, right) = (&left[..left.len() - suffix], &right[..right.len() - suffix]);
    let (removed, added) = (lines(left), lines(right));
    if removed + added == 0 {
        return diff;
    }
    writeln!(
        &mut diff,
        "@@ -{},{removed} +{},{added} @@",
        offset + usize::from(removed != 0),
        offset + usize::from(added != 0)
    )
    .expect("writing to String");
    for (prefix, body) in [('-', left), ('+', right)] {
        for line in body.split_inclusive('\n') {
            diff.push(prefix);
            diff.push_str(line);
            if !line.ends_with('\n') {
                diff.push_str("\n\\ No newline at end of file\n");
            }
        }
    }
    diff
}
