//! One trusted, bounded launch plan per execution owner. Reopening the same
//! owner only inspects the checkout and serves its journal, never dispatches.
use crate::{
    ExecutionError, ExecutionWorker, LocalHistoryServer, Result, Worktree, now_ms,
    worktree::{read_text, text_length},
};
use flint_core::{
    CheckCommand, CheckResult, HookLimits, NativeToolCancellationToken, NativeToolContext,
    NativeToolResult, NativeTools, StopHook, StopHookError, StopHookRunContext,
    StopHookRunIdentity, StopHookRunner,
};
use flint_protocol::{AgentMode, WorktreeJob};
use flint_storage::{CodePlan, History, WorktreeRecord};
use std::{
    collections::HashSet,
    fs, io,
    path::Path,
    time::{Duration, Instant},
};

fn valid_name(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    !stem.is_empty()
        && name.len() <= 255
        && !name.ends_with(['.', ' '])
        && !name.eq_ignore_ascii_case("AGENTS.md")
        && !matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        && !((stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.chars().count() == 4
            && stem.ends_with(char::is_numeric))
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '-' | ' '))
}

fn validate(job: &WorktreeJob) -> Result<()> {
    let mut names = HashSet::new();
    if job.prompt.trim().is_empty()
        || job.prompt.len() > 65536
        || !(1..=100).contains(&job.writes.len())
        || job.writes.iter().any(|write| {
            !valid_name(&write.name)
                || write.text.len() >= 1024 * 1024
                || !names.insert(write.name.to_uppercase())
        })
    {
        return Err(ExecutionError::State);
    }
    Ok(())
}

fn path_text(path: &Path) -> Result<String> {
    path.to_str()
        .map(str::to_owned)
        .ok_or(ExecutionError::Workspace)
}

impl ExecutionWorker {
    /// The bootstrapping operator supplies the roots. No endpoint accepts a job,
    /// filesystem location, verification command or permission grant.
    pub fn serve_worktree(
        &mut self,
        session: &str,
        task: &str,
        repo: &Path,
        parent: &Path,
        ipc: &Path,
        launch: Option<WorktreeJob>,
    ) -> Result<()> {
        let run_id = format!("worktree:{}:{session}:{task}", session.len());
        if session.trim().is_empty()
            || run_id.len() > 256
            || task.is_empty()
            || task.len() > 64
            || !task
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
        {
            return Err(ExecutionError::State);
        }
        let id = StopHookRunIdentity {
            session_id: session.into(),
            task_id: task.into(),
            turn_id: run_id.to_owned(),
            run_id,
        };
        let stop = NativeToolCancellationToken::default();
        if let Some(job) = &launch {
            validate(job)?;
            if self.state(&id.run_id)?.is_some() {
                return Err(ExecutionError::State);
            }
            self.history.enable_code_tasks()?;
        } else {
            self.inspect_code(&id, repo, parent, &stop)?;
        }
        let server = LocalHistoryServer::start(&self.store, session, ipc, Some(stop.clone()))
            .map_err(io::Error::other)?;
        if let Some(job) = launch
            && let Err(error) = self.execute_code(&id, repo, parent, job, &stop)
        {
            self.history.recover_incomplete_stop_hook_runs(now_ms()?)?;
            if stop.is_cancelled() || self.history.code_plan(&id.run_id)?.is_none() {
                return Err(error);
            }
            self.inspect_code(&id, repo, parent, &stop)?;
        }
        server.wait().map_err(io::Error::other)?;
        Ok(())
    }

    fn execute_code(
        &mut self,
        id: &StopHookRunIdentity,
        repo: &Path,
        parent: &Path,
        job: WorktreeJob,
        stop: &NativeToolCancellationToken,
    ) -> Result<()> {
        let tree = self.create_worktree(repo, parent, id, stop)?;
        let record = WorktreeRecord {
            repository: path_text(tree.repository())?,
            checkout: path_text(tree.root())?,
            branch: tree.branch().into(),
            base_commit: tree.base().into(),
        };
        let mut tools = NativeTools::open(tree.root(), History::open(&self.store)?)?;
        let writes: Vec<_> = job
            .writes
            .iter()
            .map(|w| (w.name.as_str(), *blake3::hash(w.text.as_bytes()).as_bytes()))
            .collect();
        let checks = writes
            .iter()
            .enumerate()
            .map(|(i, (name, _))| {
                CheckCommand::new(
                    format!("verify-{}", i + 1),
                    "native:verify-content",
                    vec![name.to_string()],
                )
            })
            .collect();
        let hook = StopHook::new(checks, HookLimits::default())?;
        let mut dirty = tree.dirty(stop)?;
        self.history.start_execution(
            &id.session_id,
            &id.task_id,
            &id.turn_id,
            &id.run_id,
            now_ms()?,
        )?;
        self.history
            .attach_plan(&id.run_id, &job.prompt, &record, &writes, dirty)?;
        let plan = self
            .history
            .code_plan(&id.run_id)?
            .ok_or(ExecutionError::State)?;
        let mut checkout = Checkout {
            id,
            tree: &tree,
            tools: &mut tools,
            plan: &plan,
        };
        for (index, write) in job.writes.into_iter().enumerate() {
            let ordinal = u32::try_from(index + 1).map_err(|_| ExecutionError::State)?;
            let step = plan.steps.get(index).ok_or(ExecutionError::State)?;
            let bytes = write.text.as_bytes();
            let path = tree.root().join(&write.name);
            // Reject links and non-regular targets before resolving any write.
            text_length(&path)?;
            Worktree::inspect(repo, tree.root(), tree.branch(), tree.base(), stop)?;
            self.history.begin_code_write(
                &id.run_id,
                ordinal,
                &write.name,
                blake3::hash(bytes).as_bytes(),
            )?;
            let ctx = context(id, &step.call_id, stop, Duration::from_secs(30))?;
            let NativeToolResult::Completed {
                snapshot_id: Some(snapshot),
                ..
            } = checkout.tools.write_file(&ctx, &path, bytes)?
            else {
                return Err(ExecutionError::Approval);
            };
            if !dirty && tree.dirty(stop)? {
                self.history.mark_worktree_dirty(&id.run_id)?;
                dirty = true;
            }
            self.history
                .finish_code_write(&id.run_id, ordinal, &snapshot)?;
        }
        hook.run_persisted(
            &mut checkout,
            &mut self.history,
            id,
            StopHookRunContext {
                cancellation: stop,
                estimated_cost_micros: None,
                repair_attempt: 0,
                repeated_error_count: 0,
            },
        )?;
        Ok(())
    }

    fn inspect_code(
        &mut self,
        id: &StopHookRunIdentity,
        repo: &Path,
        parent: &Path,
        stop: &NativeToolCancellationToken,
    ) -> Result<()> {
        let plan = self
            .history
            .code_plan(&id.run_id)?
            .ok_or(ExecutionError::State)?;
        let recorded = &plan.tree;
        let root = parent.join(format!("flint-{}", id.task_id));
        let inspect = || -> Result<Option<bool>> {
            if fs::canonicalize(repo)? != Path::new(&recorded.repository)
                || fs::canonicalize(&root)? != Path::new(&recorded.checkout)
                || recorded.branch != format!("flint/{}", id.task_id)
            {
                return Err(ExecutionError::Workspace);
            }
            let tree =
                Worktree::inspect(repo, &root, &recorded.branch, &recorded.base_commit, stop)?;
            let mut tools = NativeTools::open(tree.root(), History::open(&self.store)?)?;
            let mut checkout = Checkout {
                id,
                tree: &tree,
                tools: &mut tools,
                plan: &plan,
            };
            for step in &plan.steps {
                if step.completed_sequence.is_some() {
                    checkout.verify(&step.target, stop, Duration::from_secs(30))?;
                } else if step.started_sequence.is_some() {
                    // Matching bytes cannot prove that the interrupted call returned.
                    let matches = checkout
                        .verify(&step.target, stop, Duration::from_secs(30))
                        .is_ok();
                    return Ok(Some(matches));
                }
            }
            Ok(None)
        };
        let (code, message) = match inspect() {
            Err(_) => (
                "checkout_mismatch",
                "Cannot verify the recorded worktree or confirmed file contents. Inspect before continuing.",
            ),
            Ok(Some(true)) => (
                "write_unconfirmed",
                "File contents match, but the last started write has no checkpoint. Review its snapshot before continuing.",
            ),
            Ok(Some(false)) => (
                "write_unconfirmed",
                "The last started write has no checkpoint. Inspect its file and snapshot before continuing.",
            ),
            Ok(None) if self.state(&id.run_id)? == Some(flint_protocol::TaskState::Recovering) => (
                "execution_interrupted",
                "Execution stopped between checkpoints. Review the journal before continuing.",
            ),
            Ok(None) => return Ok(()),
        };
        self.history.report_code_issue(&id.run_id, code, message)?;
        Ok(())
    }
}

fn context<'a>(
    id: &'a StopHookRunIdentity,
    call_id: &'a str,
    stop: &NativeToolCancellationToken,
    timeout: Duration,
) -> Result<NativeToolContext<'a>> {
    Ok(NativeToolContext {
        session_id: &id.session_id,
        task_id: &id.task_id,
        turn_id: &id.turn_id,
        call_id,
        mode: AgentMode::SandboxAuto,
        plan_approved: false,
        approved_plan_scope: &[],
        can_intercept_effects: true,
        approval_request_id: None,
        now_ms: now_ms()?,
        deadline: Instant::now() + timeout,
        cancellation: stop.clone(),
    })
}

struct Checkout<'a> {
    id: &'a StopHookRunIdentity,
    tree: &'a Worktree,
    tools: &'a mut NativeTools,
    plan: &'a CodePlan,
}

impl Checkout<'_> {
    fn verify(
        &mut self,
        name: &str,
        stop: &NativeToolCancellationToken,
        timeout: Duration,
    ) -> Result<()> {
        let step = self
            .plan
            .steps
            .iter()
            .find(|step| step.target == name && valid_name(name))
            .ok_or(ExecutionError::State)?;
        let path = self.tree.root().join(name);
        let length = text_length(&path)?.ok_or(ExecutionError::Workspace)?;
        let call_id = format!("{}:verify", step.call_id);
        let ctx = context(self.id, &call_id, stop, timeout)?;
        let text = read_text(self.tools, &ctx, &path, length)?;
        if blake3::hash(text.as_bytes()).as_bytes() != &step.content_hash {
            return Err(ExecutionError::Workspace);
        }
        Ok(())
    }
}

impl StopHookRunner for Checkout<'_> {
    fn run(
        &mut self,
        check: &CheckCommand,
        timeout: Duration,
        stop: &NativeToolCancellationToken,
    ) -> std::result::Result<CheckResult, StopHookError> {
        let started = Instant::now();
        let [name] = check.args.as_slice() else {
            return Err(StopHookError::Runner("invalid content check".into()));
        };
        let valid =
            check.program == "native:verify-content" && self.verify(name, stop, timeout).is_ok();
        Ok(CheckResult {
            check_id: check.id.to_owned(),
            exit_code: Some(if valid { 0 } else { 1 }),
            timed_out: started.elapsed() >= timeout,
            cancelled: stop.is_cancelled(),
            summary: if valid {
                "verified file content"
            } else {
                "file verification failed"
            }
            .into(),
        })
    }
}
