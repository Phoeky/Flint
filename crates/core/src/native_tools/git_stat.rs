//! Fixed Git diff summary. No shell, caller-supplied options, revision expressions or pathspecs.
use super::{
    NativeToolContext, NativeToolError as Error, NativeToolKind, NativeToolResult, NativeTools,
    OperationClass, PermissionAction, PermissionOperation, lock_directories, lock_parent,
};
use std::path::Path;

const SECTION_ROWS: usize = 100;
const SECTION_BYTES: usize = 16 * 1024;

impl NativeTools {
    pub fn git_diff_stat(
        &mut self,
        context: &NativeToolContext<'_>,
        path: Option<&Path>,
        staged: bool,
        base: Option<&str>,
    ) -> Result<NativeToolResult, Error> {
        context.check_active()?;
        let _workspace = self.guard_workspace()?;
        if base.is_some_and(|name| !safe_ref(name)) {
            return Err(Error::InvalidInput(
                "base must be HEAD or a simple Git ref name",
            ));
        }
        let target = match path {
            Some(path) => {
                if path
                    .to_str()
                    .is_none_or(|s| s.starts_with('-') || s.contains(['*', '?', '[', ']']))
                {
                    return Err(Error::InvalidInput("expected one literal Git path"));
                }
                self.inspection_path(path, true)?
            }
            None => self.workspace_root.to_owned(),
        };
        // A deleted file is a valid diff target. Its parent must still be local.
        let directory = target.is_dir();
        let _guards = if directory {
            lock_directories(&target)?
        } else {
            lock_parent(&target)?
        };
        if !directory && target.try_exists()? && !target.is_file() {
            return Err(Error::InvalidInput(
                "expected a regular Git file or directory",
            ));
        }
        let kind = NativeToolKind::GitDiffStat;
        let identity = format!("staged={staged} base={}", base.unwrap_or_default());
        let operation = PermissionOperation::new(
            OperationClass::ReadOnly,
            vec![target.to_owned()],
            false,
            context.bind(kind, identity.as_bytes()),
        );
        let decision = self.evaluate(context, &operation)?;
        if decision.action != PermissionAction::Allow {
            return self.handle_decision(context, decision, kind, &target, &[identity]);
        }
        let _file = if !directory && target.try_exists()? {
            Some(self.open_verified_read(&target)?)
        } else {
            None
        };
        let Some(_git) = self.guard_git_workspace(context)? else {
            return Ok(NativeToolResult::Completed {
                output: "git_diff_stat: workspace is not a verified Git worktree.".into(),
                snapshot_id: None,
            });
        };
        let mut args = vec![
            "-c",
            "core.quotePath=false",
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            "--ignore-submodules=all",
            "--no-color",
            // Leave room for Git's ellipsis and overall totals.
            "--stat=120,80,98",
            "--numstat",
        ];
        if staged {
            args.push("--cached");
        }
        if let Some(base) = base {
            args.extend(["--end-of-options", base]);
        }
        args.push("--");
        if path.is_some() {
            args.push(self.git_relative(&target)?);
        }
        if self.evaluate(context, &operation)? != decision {
            return Err(Error::TargetChanged);
        }
        self.consume_approval_if_required(context, decision.operation_fingerprint)?;
        let (raw, truncated) = self.run_git_read(context, &args)?;
        Ok(NativeToolResult::Completed {
            output: summary(&raw, staged, truncated),
            snapshot_id: None,
        })
    }
}

// Deliberately narrower than revision syntax. Exclude ranges, ancestry,
// reflog selectors, revision:path and options even before the argument fences.
fn safe_ref(name: &str) -> bool {
    (1..=256).contains(&name.len())
        && !name.contains("..")
        && name.split('/').all(|part| {
            !part.is_empty()
                && !part.starts_with(['-', '.'])
                && !part.ends_with('.')
                && !part.ends_with(".lock")
                && part
                    .chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.'))
        })
}

#[derive(Default)]
struct Section {
    rows: usize,
    text: String,
}

impl Section {
    fn push(&mut self, line: &str) -> bool {
        if self.rows >= SECTION_ROWS || self.text.len() + line.len() + 1 > SECTION_BYTES {
            return false;
        }
        let line = crate::stop_hook::redact_line(line);
        if self.text.len() + line.len() + 1 > SECTION_BYTES {
            return false;
        }
        self.text.push_str(&line);
        self.text.push('\n');
        self.rows += 1;
        true
    }
}

fn summary(raw: &str, staged: bool, mut truncated: bool) -> String {
    // Git quotes tabs and newlines inside file names. Budget the two sections
    // independently so many numeric rows cannot crowd out the visual summary.
    let mut numeric = Section::default();
    let mut stat = Section::default();
    for line in raw.split_inclusive('\n') {
        if truncated && !line.ends_with('\n') {
            break;
        }
        let line = line.trim_end_matches(['\r', '\n']);
        let section = if line.contains('\t') {
            &mut numeric
        } else {
            &mut stat
        };
        truncated |= line.trim() == "...";
        truncated |= !section.push(line);
    }
    format!(
        "--numstat\n{}--stat\n{}[git_diff_stat staged={staged} truncated={truncated}]",
        numeric.text, stat.text,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cut_output_discards_incomplete_records_and_redacts_both_sections() {
        let raw = concat!(
            "1\t0\tpass",
            "word_notes.md\n",
            " pass",
            "word_notes.md | 1 +\n",
            " partial | 12 +"
        );
        let result = summary(raw, false, true);
        assert_eq!(
            result,
            concat!(
                "--numstat\n[redacted sensitive output]\n",
                "--stat\n[redacted sensitive output]\n",
                "[git_diff_stat staged=false truncated=true]"
            )
        );
    }
}
