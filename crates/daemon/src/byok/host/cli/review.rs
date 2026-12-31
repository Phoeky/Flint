//! Preparation and launch are distinct, single-use decisions. The model and
//! client supply neither a program path nor Git arguments.
use super::*;
use crate::Worktree;
use flint_core::GitRootIdentity;
use flint_storage::WorktreeRecord;
use std::fs::File;

pub(super) struct Review {
    repository: GitRootIdentity,
    checkout: GitRootIdentity,
    tree: Worktree,
}

impl Review {
    pub(super) fn reopen(
        &self,
        store: &Path,
        audit: &History,
        task: &StartTask,
        stop: &NativeToolCancellationToken,
    ) -> Result<WorktreeRecord> {
        let record = audit
            .desktop_worktree(&task.session_id, &task.turn_id)?
            .ok_or(ExecutionError::Workspace)?;
        let current = Worktree::reopen_desktop_with(
            self.tree.repository(),
            store,
            &task.session_id,
            &task.turn_id,
            &record,
            stop,
        )?;
        if current != self.tree {
            return Err(ExecutionError::Workspace);
        }
        Ok(record)
    }

    pub(super) fn lock(
        &self,
        store: &Path,
        audit: &History,
        task: &StartTask,
        stop: &NativeToolCancellationToken,
    ) -> Result<Vec<File>> {
        let mut guards = self.repository.lock()?;
        guards.extend(self.checkout.lock()?);
        self.reopen(store, audit, task, stop)?;
        Ok(guards)
    }

    pub(super) fn codex_impact(&self, port: u16, model: &str) -> String {
        format!(
            "在独立临时目录启动一次只读 Codex，核验任务工作树 {}，分支 {}，基准 {}。仅转交本轮问题至 http://127.0.0.1:{port}/v1/chat/completions，模型 {model}。不传文件、历史或密钥，不允许工具调用。用后清理本轮临时目录。异常退出后，工作台服务重启时会核验目录身份再清理，保留任务工作树。",
            self.tree.root().display(),
            self.tree.branch(),
            self.tree.base()
        )
    }

    pub(super) fn impact(&self) -> String {
        format!(
            "启动一次只读审阅程序。唯一参数为任务工作树，分支 {}，基准 {}。标准输入仅含本轮问题。程序可读取该工作树中的代码和规则，可在 ConPTY 中运行自身的只读子进程。",
            self.tree.branch(),
            self.tree.base()
        )
    }
}

fn preview(
    project: &Path,
    store: &Path,
    task: &StartTask,
    adapter: &Adapter,
    stop: &NativeToolCancellationToken,
    deadline: Instant,
) -> Result<(GitRootIdentity, Worktree)> {
    let repository = GitRootIdentity::repository(project)?;
    let _locks = repository.lock()?;
    let tree = Worktree::preview_desktop(project, store, task, stop)?;
    if PinnedCli::inspect_kind(project, &adapter.directory, &adapter.kind, stop, deadline).ok()
        != Some(adapter.digest)
    {
        return Err(ExecutionError::Workspace);
    }
    Ok((repository, tree))
}

pub(super) fn prepare(
    channel: &mut harness::Approval<'_, '_>,
    audit: &mut History,
    task: &StartTask,
    adapter: &Adapter,
    project: &Path,
    store: &Path,
    deadline: Instant,
) -> Result<Option<Launch>> {
    const CALL: &str = "cli-prepare";
    let stop = channel.cancellation.native().clone();
    let Ok((repository, plan)) = preview(project, store, task, adapter, &stop, deadline) else {
        return Ok(None);
    };
    let target = plan.root().to_str().ok_or(ExecutionError::Workspace)?;
    let source = project.to_str().ok_or(ExecutionError::Workspace)?;
    if target.len() > 4096 || stop.is_cancelled() || Instant::now() >= deadline {
        return Ok(None);
    }
    let mut hash = blake3::Hasher::new_derive_key("Flint prepare CLI worktree v1");
    for field in [source, target, plan.branch(), plan.base()] {
        hash.update(&(field.len() as u64).to_le_bytes());
        hash.update(field.as_bytes());
    }
    let expires = deadline.min(Instant::now() + HookLimits::default().per_command);
    let now = now_ms()?;
    let request = PermissionRequestRecord {
        request_id: format!("{}:{}:{CALL}", task.session_id, task.task_id),
        session_id: task.session_id.to_owned(),
        task_id: task.task_id.to_owned(),
        turn_id: task.turn_id.to_owned(),
        operation_fingerprint: *hash.finalize().as_bytes(),
        operation: "cli_prepare".into(),
        target: target.into(),
        arguments: vec![source.into(), plan.branch().into(), plan.base().into()],
        impact: "从指定项目和基准创建独立 Git 工作树与分支，同步根目录 AGENTS.md 和 .gitignore。本次只准备目录，启动外部程序将另行审批。".into(),
        risk: "将写入 Git 元数据并保留任务目录和分支，即使随后拒绝审阅或取消也不会自动删除。".into(),
        created_at_ms: now,
        expires_at_ms: expiry_ms(now, expires),
        state: PermissionRequestState::Pending,
        resolved_at_ms: None,
        consumed_at_ms: None,
    };
    channel.publish(Payload::ToolStarted {
        call_id: CALL.into(),
        tool: request.operation.clone(),
        detail: Some(request.target.clone()),
    })?;
    let approved = channel.confirm(audit, CALL, &request, TaskState::AwaitingApproval, expires)?;
    let guards = approved.then(|| repository.lock().ok()).flatten();
    let consumed = guards.is_some()
        && matches!(Worktree::preview_desktop(project, store, task, &stop), Ok(current) if current == plan)
        && !stop.is_cancelled()
        && Instant::now() < expires
        && audit.consume_permission_request(
            &request.request_id,
            &task.session_id,
            &task.task_id,
            request.operation_fingerprint,
            now_ms()?,
        )?;
    if approved && !consumed {
        revoke(audit, &request, &stop)?;
    }
    channel.publish(Payload::ApprovalResolved {
        request_id: request.request_id,
        approved: consumed,
    })?;
    let prepared = if consumed && !stop.is_cancelled() && Instant::now() < expires {
        channel.publish(Payload::TaskStateChanged {
            state: TaskState::Running,
        })?;
        let result = (|| -> Result<_> {
            let tree = Worktree::desktop_checked(project, store, audit, task, &stop, Some(&plan))?;
            let checkout = GitRootIdentity::checkout(tree.root())?;
            let _locks = checkout.lock()?;
            let review = Review {
                repository,
                checkout,
                tree,
            };
            let record = review.reopen(store, audit, task, &stop)?;
            channel.publish(Payload::WorktreeUpdated {
                path: dunce::simplified(review.tree.root())
                    .to_str()
                    .ok_or(ExecutionError::Workspace)?
                    .into(),
                branch: review.tree.branch().into(),
                dirty: review.tree.dirty(&stop)?,
            })?;
            let program = PinnedCli::pin_checkout(
                &record,
                &adapter.kind,
                &adapter.directory,
                adapter.digest,
                &task.prompt,
                &stop,
                deadline,
            )
            .map_err(|_| ExecutionError::Workspace)?;
            Ok(Launch {
                program,
                review: Some(review),
            })
        })();
        match result {
            Ok(launch) => Some(launch),
            Err(ExecutionError::History(error)) => return Err(error.into()),
            Err(_) => None,
        }
    } else {
        None
    };
    channel.writer.record_tool_result(
        CALL,
        prepared.is_some(),
        if prepared.is_some() {
            "已核对任务工作树，等待独立启动审批"
        } else {
            "未获批准或无法安全准备任务工作树"
        },
    )?;
    channel.notify.send_replace(None);
    Ok(prepared)
}
