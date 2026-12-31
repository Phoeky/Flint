//! Real IPC across two isolated server processes. Never bind the desktop's
//! shared endpoint or open the current user's application store.
use super::*;
use flint_daemon::LocalHistoryEndpoint;
use flint_protocol::ExportFormat;
use std::process::{Child, Command as Process};

const CHILD: &str = "FLINT_WORKBENCH_TEST_CHILD";
const ECHO: &str = "mcp__calc__echo";

struct Server(Child);

impl Server {
    fn launch(dir: &Path) -> Result<(Self, LocalHistoryClient), Box<dyn std::error::Error>> {
        let mut server = Self(
            Process::new(std::env::current_exe()?)
                .args(["--exact", thread::current().name().ok_or("test name")?])
                .current_dir(dir)
                .env(CHILD, "1")
                .spawn()?,
        );
        let start = Instant::now();
        loop {
            if server.0.try_wait()?.is_some() || start.elapsed() > Duration::from_secs(8) {
                return Err("isolated server did not start".into());
            }
            if let Ok(endpoint) = LocalHistoryEndpoint::for_directory(&dir.join("store"))
                && let Ok(mut client) = LocalHistoryClient::connect(&endpoint)
            {
                assert!(matches!(client.command(&Command::ServerInfo {})?,
                    Reply::ServerInfo {pid,..} if pid == server.0.id()));
                return Ok((server, client));
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn stop(mut self, mut client: LocalHistoryClient) -> Test {
        assert!(matches!(
            client.command(&Command::Shutdown { force: false })?,
            Reply::Accepted {}
        ));
        drop(client);
        let start = Instant::now();
        loop {
            if let Some(status) = self.0.try_wait()? {
                assert!(status.success());
                return Ok(());
            }
            assert!(start.elapsed() < Duration::from_secs(8), "shutdown stalled");
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if self.0.try_wait().expect("server status").is_none() {
            self.0.kill().expect("stop isolated test process");
            self.0.wait().expect("reap test process");
        }
    }
}

#[test]
fn reviewed_turn_survives_shutdown_and_local_delivery() -> Test {
    if std::env::var_os(CHILD).is_some() {
        let store = std::env::current_dir()?.join("store");
        LocalHistoryServer::desktop(&store)?.wait()?;
        return Ok(());
    }
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("项目");
    worktree::fixture(&root)?;
    let bin = temp.path().join("bin");
    let program = calculator(&bin)?;
    let (server, mut client) = Server::launch(temp.path())?;
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let session = workspace(&mut client, &root, &listener)?;
    let mut cursor = SessionCursor {
        session_id: session.clone(),
        after: None,
    };
    let worker = thread::spawn(move || {
        let before = respond(&listener, &full_body());
        assert!(!has_tool(&before, ECHO));
        let tools = calls(&[
            (ECHO, json!({"n":7,"undeclared":true})),
            (ECHO, json!({"n":4097})),
            (
                "create_file",
                json!({"path":"result.txt","text":"approved output"}),
            ),
        ]);
        let after = respond(&listener, &tools);
        assert!(has_tool(&after, ECHO));
        let replay = respond(&listener, &full_body());
        assert!(
            replay["messages"]
                .as_array()
                .expect("messages")
                .iter()
                .any(|m| m["role"] == "tool" && m["content"] == "x".repeat(4097))
        );
    });
    let refused = propose(&mut client, &program, true)?;
    client.command(&Command::ResolveMcp {
        request_id: refused,
        approved: false,
    })?;
    client.command(&send(&session, "before", "first"))?;
    workflow(&mut client, &mut cursor, completed)?;
    let accepted = propose(&mut client, &program, true)?;
    client.command(&Command::ResolveMcp {
        request_id: accepted,
        approved: true,
    })?;
    client.command(&send(&session, "review", "workbenchneedle"))?;
    let mut ticket = None;
    workflow(&mut client, &mut cursor, |event| {
        if let Payload::ApprovalRequested {
            operation,
            request_id,
            arguments,
            ..
        } = event
        {
            assert_eq!(operation, ECHO);
            assert!(arguments.iter().any(|a| a.contains("undeclared")));
            ticket = Some(request_id);
            return true;
        }
        assert!(
            !matches!(event, Payload::BlobRef { .. }),
            "unreviewed input reached MCP"
        );
        false
    })?;
    assert!(!bin.join("calls").exists());
    assert!(matches!(
        client.command(&Command::Shutdown { force: false })?,
        Reply::ShutdownBusy { active_tasks: 1 }
    ));
    client.command(&Command::Control {
        session_id: session.clone(),
        command: BackendControl::Reply {
            task_id: "review".into(),
            request_id: ticket.ok_or("review")?,
            approved: false,
        },
    })?;
    let mut external = false;
    workflow(&mut client, &mut cursor, |event| {
        assert!(!matches!(event, Payload::ApprovalRequested { .. }));
        external |= matches!(event, Payload::BlobRef { .. });
        completed(event)
    })?;
    worker.join().expect("loopback");
    assert!(external);
    assert_eq!(fs::metadata(bin.join("calls"))?.len(), 1);
    assert!(!root.join("result.txt").exists());
    client.command(&Command::RenameSession {
        session_id: session.clone(),
        title: "审阅记录".into(),
    })?;
    client.command(&Command::ArchiveSession {
        session_id: session.clone(),
        archived: true,
    })?;
    server.stop(client)?;

    let (server, mut client) = Server::launch(temp.path())?;
    assert!(
        matches!(client.command(&Command::Sessions{archived:Some(true),before:None})?,
        Reply::Sessions{sessions,..} if sessions.len()==1 && sessions[0].session_id==session
            && sessions[0].label=="审阅记录" && sessions[0].archived==Some(true))
    );
    client.command(&Command::ArchiveSession {
        session_id: session.clone(),
        archived: false,
    })?;
    assert!(matches!(client.command(&Command::SearchHistory{
        query:"workbenchneedle".into(),workspace_id:Some(1),limit:2
    })?,Reply::SearchResults{results} if results.len()==1 && results[0].session_id==session && results[0].turn_no==2));
    let Reply::Exported {
        mut content,
        next_after: Some(after),
        through,
    } = client.command(&Command::ExportSession {
        session_id: session.clone(),
        format: ExportFormat::Json,
    })?
    else {
        panic!("first export page")
    };
    let Reply::Exported {
        content: tail,
        next_after: None,
        ..
    } = client.command(&Command::ContinueExport {
        session_id: session.clone(),
        format: ExportFormat::Json,
        after,
        through,
    })?
    else {
        panic!("last export page")
    };
    content.push_str(&tail);
    assert!(!content.contains(&credential()));
    let export: Value = serde_json::from_str(&content)?;
    assert_eq!(export["turns"][1]["user"], "workbenchneedle");
    assert_eq!(export["turns"][1]["assistant"], "你好");
    let Reply::GitApproval { request_id, .. } = client.command(&Command::WorktreeCommit {
        session_id: session.clone(),
        turn_id: "review".into(),
        message: "local review".into(),
    })?
    else {
        panic!("commit review")
    };
    let grant = Command::ResolveGit {
        request_id,
        approved: true,
    };
    let Reply::GitResult { head, .. } = client.command(&grant)? else {
        panic!("local commit")
    };
    assert!(client.command(&grant).is_err());
    assert!(
        matches!(client.command(&Command::WorktreeSummary{session_id:session,turn_id:"review".into()})?,
        Reply::WorktreeSummary{head:tip,dirty:false,commits,..} if head==tip && commits.len()==1)
    );
    assert!(!root.join("result.txt").exists());
    assert_eq!(fs::metadata(bin.join("calls"))?.len(), 1);
    server.stop(client)
}
