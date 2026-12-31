//! Catalog reads and preference updates through the desktop owner.
use super::{Action, Command, LocalHistoryClient, LocalIpcError, Reply, Result, display, positive};
use flint_protocol::ShortcutBinding;
use std::{collections::BTreeSet, io::Write};

// Normalize only for comparison. Send the original spelling to the daemon.
fn chord_key(chord: &str) -> Option<(BTreeSet<&str>, &str)> {
    let mut parts = chord.split('+');
    let key = parts.next_back()?;
    let mut modifiers = BTreeSet::new();
    for part in parts {
        if !matches!(part, "ctrl" | "shift" | "alt" | "meta") || !modifiers.insert(part) {
            return None;
        }
    }
    let function = key
        .strip_prefix('f')
        .and_then(positive)
        .is_some_and(|n| n <= 24);
    let ordinary = (key.len() == 1 && key.as_bytes()[0].is_ascii_graphic())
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
        );
    (function || ordinary && modifiers.iter().any(|m| *m != "shift")).then_some((modifiers, key))
}

fn bindings(pairs: &[&str]) -> Option<Vec<ShortcutBinding>> {
    if !(1..=128).contains(&pairs.len()) {
        return None;
    }
    let mut actions = BTreeSet::new();
    let mut chords = BTreeSet::new();
    let mut shortcuts = Vec::with_capacity(pairs.len());
    for pair in pairs {
        let (action, chord) = pair.split_once('=')?;
        if action.is_empty()
            || action.starts_with('-')
            || action.len() > 64
            || !action
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            || chord.len() > 48
            || !actions.insert(action.to_ascii_lowercase())
        {
            return None;
        }
        let lower = chord.to_ascii_lowercase();
        let (mods, key) = chord_key(&lower)?;
        if !chords.insert((
            mods.into_iter().map(str::to_owned).collect::<Vec<_>>(),
            key.to_owned(),
        )) {
            return None;
        }
        shortcuts.push(ShortcutBinding {
            action: action.into(),
            chord: chord.into(),
        });
    }
    Some(shortcuts)
}

pub(super) fn parse<'a>(args: &[&'a str]) -> Option<Action<'a>> {
    let command = match args {
        ["search", query, rest @ ..] => return search(query, rest),
        ["prompts"] => Command::PromptTemplates { workspace_id: None },
        ["prompts", "--workspace", id] => Command::PromptTemplates {
            workspace_id: Some(positive(id)?),
        },
        ["shortcuts"] => Command::Sessions {
            before: None,
            archived: None,
        },
        ["shortcuts", "reset"] => Command::SetShortcuts { shortcuts: None },
        ["shortcuts", "set", pairs @ ..] => Command::SetShortcuts {
            shortcuts: Some(bindings(pairs)?),
        },
        _ => return None,
    };
    Some(Action::Catalog(command))
}

fn search<'a>(query: &'a str, mut args: &[&str]) -> Option<Action<'a>> {
    if query.starts_with('-')
        || query.len() > 256
        || query.contains('\0')
        || !query.chars().any(char::is_alphanumeric)
    {
        return None;
    }
    let mut workspace_id = None;
    let mut limit = None;
    let mut text = false;
    while !args.is_empty() {
        match args {
            ["--workspace", id, rest @ ..] if workspace_id.is_none() => {
                workspace_id = Some(positive(id)?);
                args = rest;
            }
            ["--limit", n, rest @ ..] if limit.is_none() => {
                limit = Some(positive(n).filter(|&n| n <= 100)?);
                args = rest;
            }
            ["--text", rest @ ..] if !text => {
                text = true;
                args = rest;
            }
            _ => return None,
        }
    }
    Some(Action::Search {
        query,
        workspace_id,
        limit: limit.unwrap_or(20),
        text,
    })
}

pub(super) fn search_results(reply: Reply, text: bool, out: &mut dyn Write) -> Result<()> {
    let Reply::SearchResults { results } = &reply else {
        return Err(LocalIpcError::InvalidFrame.into());
    };
    if !text {
        return display::json(out, &reply);
    }
    for hit in results {
        let location = if hit.turn_no == 0 {
            "标题".to_owned()
        } else {
            format!("第 {} 轮", hit.turn_no)
        };
        writeln!(
            out,
            "{}\t{location}\t{}\t{}",
            display::plain(&hit.session_id),
            display::plain(&hit.title),
            display::plain(&hit.snippet)
        )?;
    }
    out.flush()?;
    Ok(())
}

pub(super) fn catalog(
    client: &mut LocalHistoryClient,
    request: Command,
    out: &mut dyn Write,
) -> Result<()> {
    let reply = client.command(&request)?;
    match (&request, &reply) {
        (Command::Sessions { .. }, Reply::Sessions { settings, .. })
        | (Command::SetShortcuts { .. }, Reply::Settings { settings }) => {
            // Both frames also carry the provider catalog. Only expose the bindings.
            display::json(out, &serde_json::json!({"shortcuts": settings.shortcuts}))
        }
        (
            Command::WorktreeSummary {
                session_id,
                turn_id,
            },
            Reply::WorktreeSummary {
                session_id: session,
                turn_id: turn,
                ..
            },
        ) if session == session_id && turn == turn_id => display::json(out, &reply),
        (Command::GitBranches { .. }, Reply::GitBranches { .. })
        | (Command::GitRemotes { .. }, Reply::GitRemotes { .. })
        | (Command::PromptTemplates { .. }, Reply::PromptTemplates { .. })
        | (Command::McpServers {}, Reply::McpServers { .. }) => display::json(out, &reply),
        _ => Err(LocalIpcError::InvalidFrame.into()),
    }
}
