use super::*;
use crate::worktree::{read_text, text_length};
use flint_core::{NativeToolContext, NativeTools, lock_directories};
use flint_protocol::{PromptTemplate, ShortcutBinding};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
};

pub(super) fn validate(shortcuts: &[ShortcutBinding]) -> Result<()> {
    let invalid = || rejected("无效或重复的快捷键");
    let mut actions = BTreeSet::new();
    let mut chords = BTreeSet::new();
    if shortcuts.len() > 128 {
        return Err(invalid());
    }
    for item in shortcuts {
        let action = &item.action;
        if action.is_empty()
            || action.len() > 64
            || !action
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            || !actions.insert(action.to_ascii_lowercase())
            || item.chord.len() > 48
        {
            return Err(invalid());
        }
        let lower = item.chord.to_ascii_lowercase();
        let mut parts = lower.split('+');
        let key = parts.next_back().ok_or_else(invalid)?;
        let mut mods = BTreeSet::new();
        for part in parts {
            if !matches!(part, "ctrl" | "shift" | "alt" | "meta") || !mods.insert(part) {
                return Err(invalid());
            }
        }
        let function = key
            .strip_prefix('f')
            .and_then(|n| n.parse::<u8>().ok())
            .is_some_and(|n| (1..=24).contains(&n) && key == format!("f{n}"));
        if !(function
            || (mods.iter().any(|m| *m != "shift")
                && ((key.len() == 1 && key.as_bytes()[0].is_ascii_graphic())
                    || matches!(
                        key,
                        "enter"
                            | "tab"
                            | "space"
                            | "backspace"
                            | "delete"
                            | "up"
                            | "down"
                            | "left"
                            | "right"
                            | "home"
                            | "end"
                            | "escape"
                    ))))
            || !chords.insert((
                mods.into_iter().map(str::to_owned).collect::<Vec<_>>(),
                key.to_owned(),
            ))
        {
            return Err(invalid());
        }
    }
    Ok(())
}

impl Desktop {
    pub(super) fn templates(
        &self,
        workspace: Option<u32>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<DesktopReply> {
        let deadline = Instant::now() + Duration::from_secs(3);
        let store = &self.owner.store;
        let mut roots = vec![(None, store.to_owned(), "prompts")];
        if let Some(id) = workspace {
            roots.push((Some(id), self.git_root(id)?, ".flint/prompts"));
        }
        let mut templates = BTreeMap::new();
        let mut total = 0;
        let invalid = || rejected("提示词目录或文件不安全、过大或编码无效");
        for (workspace_id, root, folder) in roots {
            let dir = root.join(folder);
            let _locks = match lock_directories(&dir) {
                Ok(locks) => locks,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => return Err(invalid()),
            };
            let mut tools = NativeTools::open(&root, History::open(store).map_err(unavailable)?)
                .map_err(unavailable)?;
            let ctx = NativeToolContext {
                session_id: "prompts",
                task_id: "templates",
                turn_id: "list",
                call_id: "read",
                mode: AgentMode::Ask,
                plan_approved: false,
                approved_plan_scope: &[],
                can_intercept_effects: true,
                approval_request_id: None,
                now_ms: crate::now_ms().map_err(unavailable)?,
                deadline,
                cancellation: Default::default(),
            };
            for (index, item) in fs::read_dir(&dir).map_err(unavailable)?.enumerate() {
                if index >= 256 || cancelled() || Instant::now() >= deadline {
                    return Err(invalid());
                }
                let path = item.map_err(unavailable)?.path();
                if !path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
                {
                    continue;
                }
                let name = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .filter(|s| {
                        s.len() <= 96
                            && !s.is_empty()
                            && s.chars()
                                .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_'))
                    })
                    .ok_or_else(invalid)?;
                let size = text_length(&path)
                    .map_err(|_| invalid())?
                    .ok_or_else(invalid)?;
                total += size;
                if size > 32 * 1024 || total > 256 * 1024 {
                    return Err(invalid());
                }
                let content = read_text(&mut tools, &ctx, &path, size).map_err(|_| invalid())?;
                if !content.trim().is_empty() {
                    templates.insert(
                        name.to_owned(),
                        PromptTemplate {
                            name: name.to_owned(),
                            content,
                            workspace_id,
                        },
                    );
                }
            }
        }
        Ok(DesktopReply::PromptTemplates {
            templates: templates.into_values().collect(),
        })
    }
}
