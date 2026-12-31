//! A project can never enroll a service via project files. Only a live desktop
//! connection can confirm the exact inspected registration. No launch on save.
use super::*;
use flint_core::mcp::{Endpoint, Image, valid_id};
use flint_protocol::McpServer;
use flint_storage::{
    PermissionRequestRecord, PermissionRequestState, PermissionRevocation, mcp_binding,
};
use std::{fs, sync::Weak};

const RISK: &str = "只登记已审查、不会访问或修改项目及敏感资源的本地服务。程序以当前用户身份启动，进程组不隔离文件或网络。每轮自动发现工具，工具定义和调用结果可能发给模型。只读授权仅适用于无副作用、封闭且明确标注只读的工具，其余调用逐次审批。";
const SSE_RISK: &str = "仅登记可信的本机回环服务。摘要只绑定地址，端口可能由其他进程接管。每轮自动连接并发现工具，调用参数会发给该服务，定义和结果可能发给模型。只读授权仅适用于无副作用、封闭且明确标注只读的工具，其余调用逐次审批。";
const SESSION: &str = "mcp-settings";
const REVIEW_TTL: Duration = Duration::from_secs(120);

pub(super) type Pending = HashMap<String, Ticket>;
pub(super) struct Ticket {
    server: McpServer,
    digest: [u8; 32],
    connection: Weak<()>,
    deadline: Instant,
}

fn stale() -> BackendError {
    rejected("MCP 登记无效、过期或目标已变化，请重新审阅")
}

fn overlap(dir: &Path, root: &Path) -> bool {
    crate::worktree::overlaps(dir, root)
}

pub(super) fn check_project(db: &History, root: &Path) -> Result<()> {
    for (server, _) in db.mcp_servers().map_err(unavailable)? {
        if server.endpoint.is_some() {
            continue;
        }
        if Path::new(&server.program)
            .parent()
            .is_none_or(|dir| overlap(dir, root))
        {
            return Err(rejected("项目与受信 MCP 程序目录不能重叠"));
        }
    }
    Ok(())
}

pub(super) fn keys(db: &History) -> Result<Vec<ApiKey>> {
    db.desktop_settings()
        .map_err(unavailable)?
        .providers
        .iter()
        .map(|provider| key_for(db, provider))
        .collect()
}

#[derive(Default)]
pub(crate) struct Registrations {
    pub servers: Vec<(McpServer, [u8; 32])>,
    pub keys: Vec<ApiKey>,
}

impl Registrations {
    pub(super) fn load(db: &History, id: u32, policy: AgentMode) -> Result<Self> {
        let mut result = Self::default();
        if matches!(policy, AgentMode::SandboxAuto | AgentMode::FullAuto)
            && let Some(workspace) = db.chat_workspace(id).map_err(unavailable)?
        {
            result.servers = db
                .mcp_servers()
                .map_err(unavailable)?
                .into_iter()
                .filter(|(s, _)| s.workspace_id.is_none_or(|w| w == workspace))
                .collect();
            if !result.servers.is_empty() {
                result.keys = keys(db)?;
            }
        }
        Ok(result)
    }
}

impl Desktop {
    fn inspect_mcp(&self, server: &McpServer, cancelled: &dyn Fn() -> bool) -> Result<[u8; 32]> {
        let db = &self.owner.history;
        if let Some(workspace) = server.workspace_id {
            self.git_root(workspace)?;
        }
        let servers = db.mcp_servers().map_err(unavailable)?;
        if !valid_id(&server.id)
            || servers.len() >= 16
            || servers.iter().any(|(s, _)| s.id == server.id)
            || cancelled()
            || server.program.len() > 4096
            || server.program.chars().any(char::is_control)
            || server.arguments.len() > 32
            || server.arguments.iter().any(|arg| {
                arg.is_empty()
                    || arg.len() > 256
                    || !arg
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
                    || arg == ".."
                    || arg.to_ascii_lowercase().contains("token")
            })
        {
            return Err(stale());
        }
        let data = serde_json::to_string(server).map_err(unavailable)?;
        if redact(&data, &keys(db)?) != data {
            return Err(rejected("请勿在 MCP 配置中包含凭据"));
        }
        if server.endpoint.is_some() {
            let endpoint = Endpoint::inspect(server).map_err(|_| stale())?;
            if endpoint.canonical() != server.target() {
                return Err(stale());
            }
            return Ok(endpoint.digest());
        }
        let path = Path::new(&server.program);
        let dir = path.parent().ok_or_else(stale)?;
        if overlap(dir, &self.owner.store) || crate::worktree::overlaps_pool(&self.owner.store, dir)
        {
            return Err(stale());
        }
        for workspace in db.workspaces().map_err(unavailable)? {
            if overlap(dir, &workspace::root(db, workspace.workspace_id)?) {
                return Err(stale());
            }
        }
        let end = Instant::now() + Duration::from_secs(3);
        Ok(Image::pin(path, &|| cancelled() || Instant::now() >= end)
            .map_err(|_| stale())?
            .digest)
    }

    pub(super) fn expire_mcp(&mut self) -> Result<()> {
        if self.mcp.is_empty() {
            return Ok(());
        }
        let now = crate::now_ms().map_err(unavailable)?;
        let mut expired = Vec::new();
        for (id, ticket) in &self.mcp {
            let reason = if ticket.connection.strong_count() == 0 {
                PermissionRevocation::Disconnected
            } else if ticket.deadline <= Instant::now() {
                PermissionRevocation::Expired
            } else {
                continue;
            };
            self.owner
                .history
                .revoke_permission_request(id, SESSION, id, reason, now)
                .map_err(unavailable)?;
            expired.push(id.to_owned());
        }
        for id in expired {
            self.mcp.remove(&id);
        }
        Ok(())
    }

    pub(super) fn propose_mcp(
        &mut self,
        mut server: McpServer,
        connection: Weak<()>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<DesktopReply> {
        if connection.strong_count() == 0
            || self.mcp.len() >= 8
            || self.mcp.values().any(|t| t.server.id == server.id)
        {
            return Err(stale());
        }
        let risk = if server.endpoint.is_some() {
            let endpoint = Endpoint::inspect(&server).map_err(|_| stale())?;
            server.endpoint = Some(endpoint.canonical().to_owned());
            SSE_RISK
        } else {
            let path = Path::new(&server.program);
            if !path.is_absolute() || !workspace::local(path) {
                return Err(stale());
            }
            let canonical = fs::canonicalize(path).map_err(|_| stale())?;
            if !workspace::local(&canonical)
                || dunce::simplified(&canonical) != dunce::simplified(path)
            {
                return Err(stale());
            }
            server.program = canonical.to_str().ok_or_else(stale)?.to_owned();
            RISK
        };
        let digest = self.inspect_mcp(&server, cancelled)?;
        let db = &mut self.owner.history;
        let id = db.mcp_request_id().map_err(unavailable)?;
        let deadline = Instant::now() + REVIEW_TTL;
        let now = crate::now_ms().map_err(unavailable)?;
        let binding = mcp_binding(&server, digest).map_err(unavailable)?;
        let hash = blake3::Hash::from_bytes(digest).to_hex().to_string();
        let record = PermissionRequestRecord {
            request_id: id.clone(),
            session_id: SESSION.into(),
            task_id: id.clone(),
            turn_id: id.clone(),
            operation_fingerprint: binding,
            operation: "register_mcp".into(),
            target: server.target().to_owned(),
            arguments: server.arguments.to_vec(),
            impact: format!(
                "MCP {} workspace={:?} read_only={} BLAKE3={hash}",
                server.id, server.workspace_id, server.read_only
            ),
            risk: risk.into(),
            created_at_ms: now,
            expires_at_ms: now + REVIEW_TTL.as_millis() as u64,
            state: PermissionRequestState::Pending,
            resolved_at_ms: None,
            consumed_at_ms: None,
        };
        if db
            .register_permission_request(&record)
            .map_err(unavailable)?
            .state
            != PermissionRequestState::Pending
        {
            return Err(stale());
        }
        let reply = DesktopReply::McpApproval {
            request_id: id.clone(),
            server: server.clone(),
            digest: hash,
            risk: risk.into(),
            expires_at_ms: WireU64(record.expires_at_ms),
        };
        self.mcp.insert(
            id,
            Ticket {
                server,
                digest,
                connection,
                deadline,
            },
        );
        Ok(reply)
    }

    pub(super) fn resolve_mcp(
        &mut self,
        id: &str,
        approved: bool,
        connection: Weak<()>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<DesktopReply> {
        if !self
            .mcp
            .get(id)
            .is_some_and(|t| t.connection.ptr_eq(&connection))
        {
            return Err(stale());
        }
        let ticket = self.mcp.remove(id).ok_or_else(stale)?;
        let result = (|| {
            if approved
                && (self.inspect_mcp(&ticket.server, cancelled)? != ticket.digest
                    || Instant::now() >= ticket.deadline
                    || connection.strong_count() == 0
                    || cancelled())
            {
                return Err(stale());
            }
            let db = &mut self.owner.history;
            let now = crate::now_ms().map_err(unavailable)?;
            if !db
                .reply_permission_request(id, SESSION, id, approved, now)
                .map_err(unavailable)?
            {
                return Err(stale());
            }
            if approved {
                let binding = mcp_binding(&ticket.server, ticket.digest).map_err(unavailable)?;
                if !db
                    .consume_permission_request(id, SESSION, id, binding, now)
                    .map_err(unavailable)?
                {
                    return Err(stale());
                }
                db.register_mcp(&ticket.server, ticket.digest, id)
                    .map_err(unavailable)?;
            }
            Ok(DesktopReply::Accepted {})
        })();
        if result.is_err() {
            self.owner
                .history
                .revoke_permission_request(
                    id,
                    SESSION,
                    id,
                    PermissionRevocation::Invalidated,
                    crate::now_ms().map_err(unavailable)?,
                )
                .map_err(unavailable)?;
        }
        result
    }

    pub(super) fn remove_mcp(&mut self, id: &str) -> Result<DesktopReply> {
        self.reap()?;
        if !self.active.is_empty() {
            return Err(rejected("请先结束正在运行的任务"));
        }
        self.owner.history.remove_mcp(id).map_err(|_| stale())?;
        Ok(DesktopReply::Accepted {})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn sse_review_pins_canonical_target_and_expires_on_both_clocks() -> crate::Result<()> {
        let temp = tempfile::tempdir()?;
        let mut desktop = Desktop::open(temp.path())?;
        let connection = Arc::new(());
        let server = McpServer {
            id: "local".into(),
            workspace_id: None,
            program: String::new(),
            arguments: vec![],
            endpoint: Some("http://[::1]:00080/sse".into()),
            read_only: false,
        };
        let DesktopReply::McpApproval {
            request_id,
            server,
            expires_at_ms,
            risk,
            ..
        } = desktop
            .propose_mcp(server, Arc::downgrade(&connection), &|| false)
            .expect("review")
        else {
            panic!("missing review")
        };
        let db = &mut desktop.owner.history;
        let record = db.permission_request(&request_id)?.expect("pending audit");
        assert_eq!(record.target, "http://[::1]:80/sse");
        assert_eq!(record.target, server.target());
        assert_eq!(record.risk, risk);
        assert_eq!(expires_at_ms.0, record.created_at_ms + 120_000);
        assert_eq!(record.expires_at_ms, expires_at_ms.0);
        assert!(!db.reply_permission_request(
            &request_id,
            SESSION,
            &request_id,
            true,
            expires_at_ms.0
        )?);
        desktop.mcp.get_mut(&request_id).expect("ticket").deadline = Instant::now();
        desktop.expire_mcp().expect("expire");
        assert!(
            desktop
                .resolve_mcp(&request_id, true, Arc::downgrade(&connection), &|| false)
                .is_err()
        );
        assert!(matches!(
            desktop.owner.history.permission_revocation(&request_id)?,
            Some((PermissionRevocation::Expired, _))
        ));
        assert!(desktop.owner.history.mcp_servers()?.is_empty());
        desktop.shutdown()?;
        temp.close()?;
        Ok(())
    }
}
