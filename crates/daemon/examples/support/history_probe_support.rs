//! Shared HeavyDB-v1 expectations for release probes. Not a Cargo example target.
use flint_protocol::{ArtifactKind, HistoryBody, HistoryPage};
use std::{fs, path::Path};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
pub const SESSION: &str = "heavy-v1";
pub const LIMIT: u32 = 50;
pub const TURNS: u32 = 2_000;
pub const TOOL_BYTES: u64 = 50_000_000;

pub struct Expected {
    number: u32,
    user: String,
    assistant: String,
}

pub fn expected(seed: u64) -> Vec<Expected> {
    (TURNS - LIMIT + 1..=TURNS)
        .rev()
        .map(|number| {
            let user = format!("第 {number} 轮：复核工作区 模块-{number:04} 的变更，种子 {seed}。");
            let mut assistant = format!("检查第 {number} 个模块的输入、边界条件和回归结果。\n");
            if number.is_multiple_of(4) {
                assistant.push_str(&format!(
                    "\n```rust\nfn step_{number}(value: u64) -> u64 {{\n    value.wrapping_add({seed})\n}}\n```\n"
                ));
            }
            Expected {
                number,
                user,
                assistant,
            }
        })
        .collect()
}

pub fn fixture_seed(root: &Path) -> Result<u64> {
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(root.join("manifest.json"))?)?;
    if manifest.get("version").and_then(serde_json::Value::as_str) != Some("HeavyDB-v1") {
        return Err("expected a verified HeavyDB-v1 directory".into());
    }
    manifest
        .get("seed")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| "HeavyDB-v1 manifest has no numeric seed".into())
}

pub fn validate(page: &HistoryPage, expected: &[Expected]) -> Result<()> {
    if page.session_id != SESSION
        || page.next_before != Some(1951)
        || page.turns.len() != expected.len()
    {
        return Err("unexpected history page envelope or cursor".into());
    }
    let mut artifact_count = 0_usize;
    let mut tool_reference = false;
    let mut diff_turns = Vec::new();
    for (turn, wanted) in page.turns.iter().zip(expected) {
        if turn.number != wanted.number
            || turn.user_text != wanted.user
            || turn.assistant_text != wanted.assistant
            || turn.ask_state.is_some()
            || turn.task_id.is_some()
            || turn.turn_id.is_some()
        {
            return Err(
                format!("turn {} did not match HeavyDB-v1 full text", wanted.number).into(),
            );
        }
        for artifact in &turn.artifacts {
            artifact_count += 1;
            let HistoryBody::External { blob } = &artifact.body else {
                return Err("HeavyDB-v1 artifacts must remain external references".into());
            };
            if blob.hash.len() != 64 || blob.preview.as_str().is_empty() {
                return Err("artifact reference is missing its digest or preview".into());
            }
            match (turn.number, artifact.kind) {
                (1999, ArtifactKind::Tool)
                    if artifact.call_id == "tool-1999"
                        && blob.bytes.0 == TOOL_BYTES
                        && blob.media_type == "text/plain" =>
                {
                    tool_reference = true;
                }
                (2000 | 1960, ArtifactKind::Diff)
                    if artifact.call_id == format!("diff-{}", turn.number)
                        && blob.bytes.0 >= 256_000
                        && blob.media_type == "text/x-diff" =>
                {
                    diff_turns.push(turn.number);
                }
                _ => return Err("unexpected HeavyDB-v1 artifact".into()),
            }
        }
    }
    if artifact_count != 3 || !tool_reference || diff_turns != [2000, 1960] {
        return Err("expected exactly three artifacts including the 50MB tool reference".into());
    }
    Ok(())
}
