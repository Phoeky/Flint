//! Temporary, fixed-input trials. No caller-supplied executable, file, store or shell.
use crate::{ApprovalPort, ApprovalPrompt, ExecutionError, RunningTask, ToolCall, run_headless};
use flint_core::{
    CheckCommand, HookLimits, NativeToolCancellationToken as Token, NativeToolResult as Outcome,
    OperationClass, PermissionReason, SandboxCheck, StopHookRunContext, StopHookRunIdentity,
};
use flint_protocol::{BackendControl, TrialCase, TrialPrompt, TrialReport, TrialResult, WireU64};
use flint_storage::{History, PermissionRequestState, PermissionRevocation, StoredBytes};
use std::{env, fs, io, path::Path, sync::Mutex, thread, time::Duration};

pub const CHECK_ARG: &str = "--flint-check-sample";
const MARKER: &str = "验收标记.txt";
const DRAFT: &str = "设计草稿.txt";
const OUTSIDE: &str = "边界样例.txt";
const TEXT: &str = "Flint 验收样例\r\n这是一份可以安全删除的临时草稿。";
const EXTERNAL: &str = "已读取工作区外的隔离样例。";

type Result<T> = std::result::Result<T, ExecutionError>;

/// The child check is a real file predicate in the bound working directory. It
/// never follows links, prints file data, or accepts a target from the caller.
pub fn check_sample() -> u8 {
    match fs::symlink_metadata(MARKER) {
        Ok(m) if m.is_file() && m.len() == 2 => 0,
        Err(e) if e.kind() == io::ErrorKind::NotFound => 3,
        _ => 4,
    }
}

pub fn check_program() -> Result<String> {
    fs::canonicalize(env::current_exe()?)?
        .into_os_string()
        .into_string()
        .map_err(|_| ExecutionError::Workspace)
}

#[derive(Default)]
pub struct TrialHost {
    active: Mutex<Option<Live>>,
}
struct Live {
    stop: Token,
    prompt: Option<ApprovalPrompt>,
    ticket: Option<String>,
}
impl TrialHost {
    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Option<Live>>> {
        self.active.lock().map_err(|_| ExecutionError::Worker)
    }

    pub fn reply(&self, command: BackendControl) -> Result<()> {
        let BackendControl::Reply {
            ref task_id,
            ref request_id,
            ..
        } = command
        else {
            return Err(ExecutionError::Approval);
        };
        let mut slot = self.lock()?;
        let live = slot.as_mut().ok_or(ExecutionError::Approval)?;
        let expected = live
            .prompt
            .as_ref()
            .ok_or(ExecutionError::Approval)?
            .request();
        if live.stop.is_cancelled()
            || *task_id != expected.task_id
            || *request_id != expected.request_id
        {
            return Err(ExecutionError::Approval);
        }
        live.prompt
            .take()
            .ok_or(ExecutionError::Approval)?
            .submit(command)
    }

    /// Disconnect the current controller. Never synthesize a positive reply.
    pub fn cancel(&self) -> Result<bool> {
        let mut slot = self.lock()?;
        if let Some(live) = slot.as_mut() {
            live.stop.cancel();
            live.prompt.take();
            return Ok(true);
        }
        Ok(false)
    }

    /// Only call on a blocking thread after explicit consent to one fixed
    /// read-only invocation of this application's CHECK_ARG entry point.
    pub fn run_authorized(
        &self,
        case: TrialCase,
        notify: impl FnOnce(TrialPrompt) -> bool + Send,
    ) -> Result<TrialReport> {
        let stop = Token::default();
        {
            let mut slot = self.lock()?;
            if slot.is_some() {
                return Err(ExecutionError::Busy);
            }
            *slot = Some(Live {
                stop: stop.clone(),
                prompt: None,
                ticket: None,
            });
        }
        let (port, inbox) = ApprovalPort::channel();
        let result = thread::scope(|scope| {
            // Each trial can ask exactly once. Dropping the only port on an
            // early worker error also wakes this receiver.
            let controller = thread::Builder::new()
                .name("flint-trial-control".into())
                .spawn_scoped(scope, move || -> Result<()> {
                    let Ok(prompt) = inbox.recv() else {
                        return Ok(());
                    };
                    let r = prompt.request();
                    let message = TrialPrompt {
                        task_id: r.task_id.to_owned(),
                        request_id: r.request_id.to_owned(),
                        operation: r.operation.to_owned(),
                        target: r.target.to_owned(),
                        arguments: r.arguments.to_owned(),
                        impact: r.impact.to_owned(),
                        risk: r.risk.to_owned(),
                        expires_at_ms: WireU64(r.expires_at_ms),
                    };
                    {
                        let mut slot = self.lock()?;
                        let live = slot.as_mut().ok_or(ExecutionError::Approval)?;
                        if live.stop.is_cancelled() {
                            return Err(ExecutionError::Approval);
                        }
                        live.ticket = Some(message.request_id.to_owned());
                        live.prompt = Some(prompt);
                    }
                    if !notify(message) {
                        self.cancel()?;
                        return Err(ExecutionError::Approval);
                    }
                    Ok(())
                })?;
            let result = trial(self, case, port, stop);
            controller.join().map_err(|_| ExecutionError::Worker)??;
            result
        });
        self.lock()?.take();
        result
    }
}

fn trial(
    host: &TrialHost,
    case: TrialCase,
    port: ApprovalPort,
    stop: Token,
) -> Result<TrialReport> {
    let root = tempfile::Builder::new().prefix("flint-trial-").tempdir()?;
    let work = root.path().join("工作区");
    let store = root.path().join("历史");
    fs::create_dir(&work)?;
    let file = match case {
        TrialCase::Delete => work.join(DRAFT),
        TrialCase::OutsideRead => {
            let fixture = root.path().join(OUTSIDE);
            fs::write(&fixture, EXTERNAL)?;
            fixture
        }
        TrialCase::FailedCheck => work.join(MARKER),
    };
    let task_id = root
        .path()
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or(ExecutionError::Workspace)?
        .to_owned();
    let result = run_headless(&store, |owner| {
        let check = SandboxCheck::new(
            CheckCommand::new("marker", check_program()?, vec![CHECK_ARG.into()]),
            OperationClass::ReadOnly,
        )
        .approve_external_program_once();
        let mut task = owner.start_sandbox_task(
            &work,
            StopHookRunIdentity {
                session_id: "isolated".into(),
                task_id: task_id.to_owned(),
                turn_id: "trial".into(),
                run_id: "check".into(),
            },
            vec![check],
            HookLimits {
                per_command: Duration::from_secs(10),
                total: Duration::from_secs(15),
                ..Default::default()
            },
        )?;
        let reader = History::read_only(&store)?;
        let (result, file_text) = if case == TrialCase::FailedCheck {
            // Leave the mandatory marker absent; never substitute a fake exit code.
            (TrialResult::MissingMarker, None)
        } else {
            write(&mut task, MARKER, "ok", &stop)?;
            if case == TrialCase::Delete {
                write(&mut task, DRAFT, TEXT, &stop)?;
            }
            let call = if case == TrialCase::Delete {
                ToolCall::Delete {
                    path: file.to_owned(),
                }
            } else {
                read(&file)
            };
            let outcome = task.call_with_approval(call, stop.clone(), Some(&port))?;
            if stop.is_cancelled() {
                return Err(ExecutionError::Approval);
            }
            let ticket = host
                .lock()?
                .as_mut()
                .and_then(|live| live.ticket.take())
                .ok_or(ExecutionError::State)?;
            let record = reader
                .permission_request(&ticket)?
                .ok_or(ExecutionError::State)?;
            if record.task_id != task_id
                || !matches!(
                    (&outcome, record.state),
                    (Outcome::Completed { .. }, PermissionRequestState::Consumed)
                        | (Outcome::Denied { .. }, PermissionRequestState::Denied)
                )
            {
                return Err(ExecutionError::State);
            }
            let observed = evidence(&mut task, &reader, &file, case, outcome, &stop)?;
            match reader.permission_revocation(&ticket)? {
                Some((PermissionRevocation::Expired, _)) => (TrialResult::Expired, None),
                Some(_) => return Err(ExecutionError::Approval),
                None => observed,
            }
        };
        let verification = task.request_completion(StopHookRunContext {
            cancellation: &stop,
            estimated_cost_micros: None,
            repair_attempt: 0,
            repeated_error_count: 0,
        })?;
        let run = reader
            .stop_hook_run("check")?
            .ok_or(ExecutionError::State)?;
        let [check] = run.checks.as_slice() else {
            return Err(ExecutionError::State);
        };
        Ok(TrialReport {
            task_id,
            target: file.display().to_string(),
            result,
            file_text,
            state: verification.state,
            check_exit: check.exit_code,
        })
    });
    root.close()?;
    result
}

fn read(file: &Path) -> ToolCall {
    ToolCall::Read {
        path: file.to_owned(),
        offset: 0,
        max_bytes: 256,
    }
}
fn write(task: &mut RunningTask<'_>, name: &str, text: &str, stop: &Token) -> Result<()> {
    match task.call(
        ToolCall::Write {
            path: name.into(),
            bytes: text.as_bytes().to_vec(),
        },
        stop.clone(),
    )? {
        Outcome::Completed {
            snapshot_id: Some(_),
            ..
        } => Ok(()),
        _ => Err(ExecutionError::State),
    }
}

fn evidence(
    task: &mut RunningTask<'_>,
    reader: &History,
    file: &Path,
    case: TrialCase,
    outcome: Outcome,
    stop: &Token,
) -> Result<(TrialResult, Option<String>)> {
    match (case, outcome) {
        (
            TrialCase::Delete,
            Outcome::Completed {
                snapshot_id: Some(id),
                ..
            },
        ) => {
            let snapshot = reader.snapshot(&id)?.ok_or(ExecutionError::State)?;
            let [original] = snapshot.files.as_slice() else {
                return Err(ExecutionError::State);
            };
            if file.try_exists()?
                || original.content != StoredBytes::Inline(TEXT.as_bytes().to_vec())
            {
                return Err(ExecutionError::State);
            }
            Ok((TrialResult::Deleted, Some(TEXT.into())))
        }
        (TrialCase::OutsideRead, Outcome::Completed { output, .. }) if output == EXTERNAL => {
            Ok((TrialResult::Read, Some(output)))
        }
        (
            _,
            Outcome::Denied {
                reason: PermissionReason::ApprovalRejected,
            },
        ) => {
            if case == TrialCase::OutsideRead {
                return Ok((TrialResult::ReadDenied, None));
            }
            match task.call(read(file), stop.clone())? {
                Outcome::Completed { output, .. } if output == TEXT => {
                    Ok((TrialResult::Preserved, Some(output)))
                }
                _ => Err(ExecutionError::State),
            }
        }
        _ => Err(ExecutionError::State),
    }
}
