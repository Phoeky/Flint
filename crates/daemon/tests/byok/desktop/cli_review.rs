use super::*;
use flint_storage::{History, PermissionRequestState, PermissionRevocation};
use std::path::PathBuf;
use worktree::{fixture, git};

#[path = "cli_codex.rs"]
mod codex;
#[path = "cli_flood.rs"]
mod flood;

fn build_review(dir: &Path) -> Test {
    fs::create_dir(dir)?;
    // Resolve the test-only binary through Cargo, including custom target
    // directories. Never search PATH or use a user's installed program.
    let built = Process::new(env!("CARGO"))
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args([
            "build",
            "--offline",
            "--locked",
            "--profile",
            if cfg!(debug_assertions) {
                "dev"
            } else {
                "release"
            },
            "-p",
            "pty_flood",
            "--example",
            "flint-review",
            "--message-format=json",
        ])
        .output()?;
    assert!(built.status.success(), "review compiler failed");
    let mut image = None;
    for line in std::str::from_utf8(&built.stdout)?.lines() {
        let item: Value = serde_json::from_str(line)?;
        if item["reason"] == "compiler-artifact" && item["target"]["name"] == "flint-review" {
            image = item["executable"].as_str().map(PathBuf::from);
        }
    }
    fs::copy(
        image.ok_or("missing review fixture")?,
        dir.join("flint-review.exe"),
    )?;
    fs::write(dir.join("isolated-fixture"), "")?;
    fs::write(dir.join("child-lock"), "")?;
    Ok(())
}

fn register(store: &Path, root: &Path, dir: &Path) -> Test {
    let command = |action: &str| {
        let mut cmd = Process::new(env!("CARGO_BIN_EXE_flint-daemon"));
        cmd.arg(action)
            .arg(store)
            .arg(root)
            .arg(dir)
            .arg("--worktree");
        cmd
    };
    let inspect = command("inspect-cli").output()?;
    assert!(inspect.status.success(), "worktree inspection failed");
    let digest = std::str::from_utf8(&inspect.stdout)?.trim();
    assert_eq!(digest.len(), 64);
    assert!(!command("register-cli").output()?.status.success());
    assert!(
        !command("register-cli")
            .args(["--expect-blake3", &"0".repeat(64)])
            .output()?
            .status
            .success()
    );
    assert!(
        command("register-cli")
            .args(["--expect-blake3", digest])
            .output()?
            .status
            .success()
    );
    let status = Process::new(env!("CARGO_BIN_EXE_flint-daemon"))
        .arg("cli-status")
        .arg(store)
        .arg(root)
        .output()?;
    assert!(status.status.success());
    assert_eq!(std::str::from_utf8(&status.stdout)?.trim(), "verified");
    assert!(!dir.join("started").exists());
    Ok(())
}

#[test]
fn review_is_explicit_git_only_and_never_inherited_from_an_ask_selection() -> Test {
    let temp = tempfile::tempdir()?;
    let store = temp.path().join("private");
    let project = temp.path().join("project");
    let plain = temp.path().join("plain");
    let ask_dir = temp.path().join("ask");
    let review_dir = temp.path().join("review");
    fixture(&project)?;
    fs::create_dir(&plain)?;
    let server = LocalHistoryServer::desktop(&store)?;
    let mut client = LocalHistoryClient::connect(server.endpoint())?;
    for root in [&project, &plain] {
        client.command(&Command::AddWorkspace {
            root_path: root.to_string_lossy().into_owned(),
        })?;
    }
    client.command(&Command::Create {
        workspace_id: Some(1),
    })?;
    drop(client);
    server.shutdown()?;
    install(&store, &project, &ask_dir)?;
    build_review(&review_dir)?;
    let old = History::open(&store)?;
    old.select_cli(1)?;
    drop(old);
    // Recreate the old catalog shape, then exercise read-only status before migration.
    let catalog = rusqlite::Connection::open(store.join("history.sqlite3"))?;
    catalog.execute_batch("ALTER TABLE desktop_cli DROP COLUMN worktree")?;
    drop(catalog);
    let status = Process::new(env!("CARGO_BIN_EXE_flint-daemon"))
        .arg("cli-status")
        .arg(&store)
        .arg(&project)
        .output()?;
    assert!(status.status.success());
    assert_eq!(std::str::from_utf8(&status.stdout)?.trim(), "verified");
    let db = History::open(&store)?;
    db.init_desktop()?;
    assert!(!db.cli_uses_worktree(1)? && db.chat_uses_cli(1)?);
    drop(db);
    let inspect = |root: &Path, dir: &Path| {
        Process::new(env!("CARGO_BIN_EXE_flint-daemon"))
            .arg("inspect-cli")
            .arg(&store)
            .arg(root)
            .arg(dir)
            .arg("--worktree")
            .output()
    };
    assert!(!inspect(&plain, &review_dir)?.status.success());
    assert!(!inspect(&project, &ask_dir)?.status.success());
    register(&store, &project, &review_dir)?;
    let server = LocalHistoryServer::desktop(&store)?;
    let mut client = LocalHistoryClient::connect(server.endpoint())?;
    assert!(client.command(&ask("stale")).is_err());
    client.command(&Command::SelectCli {
        session_id: "chat-1".into(),
    })?;
    fs::rename(project.join(".git"), project.join("retired"))?;
    client.command(&ask("missing"))?;
    let mut cursor = SessionCursor {
        session_id: "chat-1".into(),
        after: None,
    };
    workflow(&mut client, &mut cursor, |event| {
        assert!(!matches!(
            event,
            Payload::ApprovalRequested { .. }
                | Payload::WorktreeUpdated { .. }
                | Payload::TextDelta { .. }
                | Payload::ToolStarted { .. }
        ));
        matches!(
            event,
            Payload::TaskStateChanged {
                state: TaskState::Failed
            }
        )
    })?;
    assert!(!temp.path().join("FlintWorktrees").exists());
    assert!(!review_dir.join("started").exists() && !ask_dir.join("started").exists());
    drop(client);
    server.shutdown()?;
    Ok(())
}

fn approval(
    client: &mut LocalHistoryClient,
    cursor: &mut SessionCursor,
    turn: &str,
    prepare: bool,
    grant: bool,
) -> Result<(Command, PathBuf, String), Box<dyn std::error::Error>> {
    let mut updated = None;
    let mut pending = None;
    let mut grants = vec![];
    workflow(client, cursor, |event| match event {
        Payload::ApprovalResolved { approved, .. } => {
            grants.push(approved);
            false
        }
        Payload::WorktreeUpdated { path, branch, .. } => {
            assert!(branch.starts_with("flint/task-"));
            updated = Some(PathBuf::from(path));
            false
        }
        Payload::ApprovalRequested {
            request_id,
            operation,
            target,
            arguments,
            impact,
            ..
        } => {
            let tree = if prepare {
                assert_eq!(operation, "cli_prepare");
                assert!(arguments.iter().any(|s| s.starts_with("flint/task-")));
                assert!(arguments.iter().any(|s| s.len() == 40 || s.len() == 64));
                assert!(updated.is_none() && grants.is_empty());
                PathBuf::from(target)
            } else {
                assert_eq!(operation, "cli_review");
                assert!(target.ends_with("flint-review.exe"));
                assert_eq!(arguments.len(), 1);
                assert!(impact.contains("只读") && impact.contains("flint/task-"));
                assert_eq!(grants, [true]);
                let path = PathBuf::from(&arguments[0]);
                assert_eq!(Some(dunce::simplified(&path)), updated.as_deref());
                path
            };
            pending = Some((
                Command::Control {
                    session_id: "chat-1".into(),
                    command: BackendControl::Reply {
                        request_id: request_id.to_owned(),
                        task_id: turn.into(),
                        approved: grant,
                    },
                },
                tree,
                request_id,
            ));
            true
        }
        Payload::TextDelta { .. } => panic!("premature text"),
        _ => false,
    })?;
    pending.ok_or_else(|| "missing approval".into())
}

#[test]
fn interrupted_review_revokes_the_live_ticket_and_never_restarts_the_cli() -> Test {
    use flint_daemon::LocalHistoryEndpoint;
    use std::{env, time::Instant};

    // The child runs the real desktop owner on a temporary store and pipe,
    // never the default single-user endpoint of a running installation.
    const CHILD: &str = "FLINT_REVIEW_TEST_OWNER";
    if let Some(path) = env::var_os(CHILD) {
        let parent = PathBuf::from(path);
        let server = LocalHistoryServer::desktop(&parent.join("store"))?;
        fs::File::create_new(parent.join("ready"))?;
        server.wait()?;
        return Ok(());
    }
    let temp = tempfile::tempdir()?;
    let store = temp.path().join("store");
    let root = temp.path().join("project");
    let dir = temp.path().join("adapter");
    fixture(&root)?;
    build_review(&dir)?;
    let server = LocalHistoryServer::desktop(&store)?;
    let mut client = LocalHistoryClient::connect(server.endpoint())?;
    client.command(&Command::AddWorkspace {
        root_path: root.to_string_lossy().into_owned(),
    })?;
    client.command(&Command::Create {
        workspace_id: Some(1),
    })?;
    drop(client);
    server.shutdown()?;
    register(&store, &root, &dir)?;
    let endpoint = LocalHistoryEndpoint::for_directory(&store)?;
    let mut cursor = SessionCursor {
        session_id: "chat-1".into(),
        after: None,
    };
    for turn in ["preparing", "launching", "running"] {
        let mut child = Process::new(env::current_exe()?)
            .args(["--exact", thread::current().name().ok_or("test name")?])
            .env(CHILD, temp.path())
            .stdout(std::process::Stdio::null())
            .spawn()?;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
            || -> Result<_, Box<dyn std::error::Error>> {
                let deadline = Instant::now() + Duration::from_secs(15);
                let ready = temp.path().join("ready");
                while !ready.is_file() {
                    assert!(
                        child.try_wait()?.is_none() && Instant::now() < deadline,
                        "owner not ready"
                    );
                    thread::sleep(Duration::from_millis(10));
                }
                fs::remove_file(ready)?;
                let mut client = LocalHistoryClient::connect(&endpoint)?;
                client.command(&Command::SelectCli {
                    session_id: "chat-1".into(),
                })?;
                client.command(&ask(turn))?;
                let first = approval(&mut client, &mut cursor, turn, true, true)?;
                if turn == "preparing" {
                    return Ok(first);
                }
                client.command(&first.0)?;
                let second = approval(&mut client, &mut cursor, turn, false, true)?;
                if turn == "running" {
                    client.command(&second.0)?;
                    while !child_running(&dir)? {
                        assert!(Instant::now() < deadline, "ConPTY not live");
                        thread::sleep(Duration::from_millis(10));
                    }
                }
                Ok(second)
            },
        ));
        child.kill()?;
        assert!(!child.wait()?.success());
        let (reply, path, id) = result.unwrap_or_else(|panic| std::panic::resume_unwind(panic))?;
        let server = LocalHistoryServer::desktop(&store)?;
        let mut client = LocalHistoryClient::connect(server.endpoint())?;
        let audit = History::read_only(&store)?;
        let running = turn == "running";
        let ticket = audit.permission_request(&id)?.ok_or("missing approval")?;
        if running {
            assert_eq!(ticket.state, PermissionRequestState::Consumed);
            assert_eq!(
                audit.stop_hook_run("chat-1:running")?.ok_or("check")?.state,
                flint_storage::StopHookRunState::Interrupted
            );
            let deadline = Instant::now() + Duration::from_secs(5);
            while child_running(&dir)? {
                assert!(Instant::now() < deadline, "ConPTY survived owner death");
                thread::sleep(Duration::from_millis(10));
            }
        } else {
            assert_eq!(ticket.state, PermissionRequestState::Denied);
            assert_eq!(
                audit.permission_revocation(&id)?.map(|r| r.0),
                Some(PermissionRevocation::Interrupted)
            );
        }
        finish(&mut client, &mut cursor, TaskState::Failed, running)?;
        assert!(client.command(&reply).is_err());
        assert!(client.command(&ask(turn)).is_err());
        assert_eq!(path.exists(), turn != "preparing");
        assert_eq!(dir.join("started").exists(), running);
        assert!(audit.chat_context("chat-1")?.is_empty());
        drop(client);
        server.shutdown()?;
    }
    Ok(())
}

fn child_running(dir: &Path) -> std::io::Result<bool> {
    match fs::File::open(dir.join("child-lock")) {
        Ok(_) => Ok(false),
        Err(error) if error.raw_os_error() == Some(32) => Ok(true), // ERROR_SHARING_VIOLATION
        Err(error) => Err(error),
    }
}

fn reconnect_review(
    mut client: LocalHistoryClient,
    server: &LocalHistoryServer,
    cursor: &mut SessionCursor,
    turn: &str,
    dir: &Path,
    path: &Path,
    launch: &Command,
) -> Result<LocalHistoryClient, Box<dyn std::error::Error>> {
    let db = History::read_only(&dir.parent().ok_or("fixture")?.join("store"))?;
    let started = dir.join("started");
    let Command::Control {
        command: BackendControl::Reply {
            request_id: request,
            ..
        },
        ..
    } = launch
    else {
        panic!("missing approval")
    };
    let read = Command::ReadTerminal {
        session_id: "chat-1".into(),
        turn_id: turn.into(),
        after: WireU64(0),
    };
    let end = std::time::Instant::now() + Duration::from_secs(5);
    while !matches!(client.command(&read)?, Reply::TerminalPage { text, more: true, .. }
                        if text.contains("已开始审阅") && text.contains("terminal-only")
                        && text.contains("[redacted sensitive output]") && !text.contains("hidden-message"))
    {
        assert!(
            std::time::Instant::now() < end,
            "review did not reach terminal"
        );
        thread::sleep(Duration::from_millis(10));
    }
    drop(client);
    client = LocalHistoryClient::connect(server.endpoint())?;
    assert!(child_running(dir)?, "missing live ConPTY child");
    assert!(client.command(launch).is_err());
    assert!(
        matches!(client.command(&read)?, Reply::TerminalPage { text, more: true, .. } if text.contains("已开始审阅"))
    );
    let input: Value = serde_json::from_slice(&fs::read(&started)?)?;
    assert_eq!(
        input,
        json!({"version":1,"prompt":format!("{turn} 中文\n--test")})
    );
    let expected = match turn {
        "wait-stop" => {
            client.command(&Command::Cancel {
                session_id: "chat-1".into(),
                task_id: turn.into(),
            })?;
            TaskState::Cancelled
        }
        "wait-changed" => {
            git(path, &["symbolic-ref", "HEAD", "refs/heads/main"])?;
            fs::write(dir.join("finish"), "")?;
            TaskState::Failed
        }
        "wait-fail" => {
            fs::write(dir.join("fail"), "")?;
            fs::write(dir.join("finish"), "")?;
            TaskState::Failed
        }
        _ => {
            fs::write(dir.join("finish"), "")?;
            TaskState::Completed
        }
    };
    finish(&mut client, cursor, expected, true)?;
    assert!(!child_running(dir)?, "ConPTY child outlived its owner");
    let Reply::TerminalPage {
        text,
        more: false,
        dropped: WireU64(0),
        next,
        ..
    } = client.command(&read)?
    else {
        panic!("missing terminal EOF")
    };
    assert_eq!(next.0, text.len() as u64);
    assert!(
        text.contains("terminal-only")
            && !text.contains("有效回答")
            && !text.contains("hidden-message")
    );
    if turn != "wait-stop" {
        assert!(text.contains("review-end 中文"), "missing ConPTY tail");
    }
    if turn == "wait-fail" {
        fs::remove_file(dir.join("fail"))?;
        let run = db
            .stop_hook_run("chat-1:wait-fail")?
            .ok_or("missing exit")?;
        assert_eq!(run.checks[0].exit_code, Some(7));
    }
    if turn != "wait-stop" {
        fs::remove_file(dir.join("finish"))?;
    }
    if turn == "wait-changed" {
        let run = db
            .stop_hook_run("chat-1:wait-changed")?
            .ok_or("missing Stop Hook")?;
        assert_eq!(run.state, flint_storage::StopHookRunState::Failed);
        assert!(
            run.checks[0]
                .summary
                .as_deref()
                .is_some_and(|s| s.contains("changed during execution"))
        );
    }
    assert_eq!(
        db.permission_request(request)?
            .ok_or("missing decision")?
            .state,
        PermissionRequestState::Consumed
    );

    Ok(client)
}

#[test]
fn worktree_review_needs_two_live_decisions_and_revalidates_each_identity() -> Test {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("主 仓库");
    let store = temp.path().join("store");
    let dir = temp.path().join("只读程序");
    fixture(&root)?;
    build_review(&dir)?;
    let server = LocalHistoryServer::desktop(&store)?;
    let mut client = LocalHistoryClient::connect(server.endpoint())?;
    client.command(&Command::AddWorkspace {
        root_path: root.to_string_lossy().into_owned(),
    })?;
    client.command(&Command::Create {
        workspace_id: Some(1),
    })?;
    drop(client);
    server.shutdown()?;
    register(&store, &root, &dir)?;
    let server = LocalHistoryServer::desktop(&store)?;
    let mut client = LocalHistoryClient::connect(server.endpoint())?;
    client.command(&Command::SelectCli {
        session_id: "chat-1".into(),
    })?;
    let mut cursor = SessionCursor {
        session_id: "chat-1".into(),
        after: None,
    };
    let db = History::read_only(&store)?;
    let started = dir.join("started");
    let cancel = |turn: &str| Command::Cancel {
        session_id: "chat-1".into(),
        task_id: turn.into(),
    };
    for turn in [
        "deny",
        "cancel",
        "replace",
        "advance",
        "decline",
        "stop",
        "swap",
        "marker",
        "switch",
        "image",
        "wait-stop",
        "wait-fail",
        "wait-changed",
        "wait-ok",
    ] {
        client.command(&ask(turn))?;
        let (prepare, planned, id) =
            approval(&mut client, &mut cursor, turn, true, turn != "deny")?;
        assert!(!planned.exists() && !started.exists());
        match turn {
            "replace" => {
                let moved = temp.path().join("original");
                // Windows won't move a directory containing an open child.
                // Move the marker independently and keep the same commit.
                let marker = temp.path().join("repo-marker");
                fs::rename(root.join(".git"), &marker)?;
                fs::rename(&root, &moved)?;
                fs::create_dir(&root)?;
                fs::rename(&marker, root.join(".git"))?;
                client.command(&prepare)?;
                finish(&mut client, &mut cursor, TaskState::Failed, false)?;
                fs::rename(root.join(".git"), moved.join(".git"))?;
                fs::rename(&root, temp.path().join("replacement"))?;
                fs::rename(moved, &root)?;
            }
            "advance" | "deny" | "cancel" => {
                if turn == "advance" {
                    git(
                        &root,
                        &["commit", "--allow-empty", "--no-gpg-sign", "-qm", "updated"],
                    )?;
                }
                let expected = if turn == "cancel" {
                    client.command(&cancel(turn))?;
                    TaskState::Cancelled
                } else {
                    client.command(&prepare)?;
                    TaskState::Failed
                };
                finish(&mut client, &mut cursor, expected, false)?;
            }
            _ => {
                client.command(&prepare)?;
                let (launch, path, request) =
                    approval(&mut client, &mut cursor, turn, false, turn != "decline")?;
                assert_eq!(path, planned.canonicalize()?);
                assert!(client.command(&prepare).is_err());
                assert!(path.starts_with(temp.path().canonicalize()?.join("FlintWorktrees")));
                assert!(!started.exists());
                let record = db
                    .desktop_worktree("chat-1", turn)?
                    .ok_or("unrecorded checkout")?;
                assert_eq!(Path::new(&record.checkout), path);
                assert_eq!(record.base_commit, git(&root, &["rev-parse", "HEAD"])?);
                match turn {
                    "swap" => {
                        let old = temp.path().join("old-checkout");
                        let marker = temp.path().join("checkout-marker");
                        fs::rename(path.join(".git"), &marker)?;
                        fs::rename(&path, &old)?;
                        fs::create_dir(&path)?;
                        fs::rename(marker, path.join(".git"))?;
                    }
                    "switch" => {
                        git(&path, &["switch", "-qc", "other"])?;
                    }
                    "marker" => {
                        let old = temp.path().join("original-marker");
                        fs::rename(path.join(".git"), &old)?;
                        fs::copy(&old, path.join(".git"))?;
                    }
                    "image" => {
                        fs::rename(dir.join("flint-review.exe"), dir.join("original.exe"))?;
                        fs::copy(dir.join("original.exe"), dir.join("flint-review.exe"))?;
                    }
                    _ => {}
                }
                if turn == "stop" {
                    client.command(&cancel(turn))?;
                } else {
                    client.command(&launch)?;
                }
                if turn.starts_with("wait") {
                    client =
                        reconnect_review(client, &server, &mut cursor, turn, &dir, &path, &launch)?;
                    fs::remove_file(&started)?;
                } else {
                    let expected = if turn == "stop" {
                        TaskState::Cancelled
                    } else {
                        TaskState::Failed
                    };
                    finish(&mut client, &mut cursor, expected, false)?;
                    assert!(client.command(&launch).is_err());
                    assert!(!started.exists());
                    assert_eq!(
                        db.permission_request(&request)?
                            .ok_or("no launch audit")?
                            .state,
                        PermissionRequestState::Denied
                    );
                    if matches!(turn, "swap" | "marker" | "switch" | "image") {
                        assert_eq!(
                            db.permission_revocation(&request)?.map(|v| v.0),
                            Some(PermissionRevocation::Invalidated)
                        );
                    }
                }
                continue;
            }
        }
        assert!(!planned.exists() && !started.exists());
        assert!(db.desktop_worktree("chat-1", turn)?.is_none());
        assert_eq!(
            db.permission_request(&id)?
                .ok_or("no preparation audit")?
                .state,
            PermissionRequestState::Denied
        );
        assert!(client.command(&prepare).is_err());
        assert!(git(&root, &["branch", "--list", "flint/*"])?.is_empty());
    }
    assert_eq!(fs::read_to_string(root.join("src.txt"))?, "未提交的修改\n");
    assert_eq!(git(&root, &["branch", "--show-current"])?, "main");
    assert_eq!(
        db.chat_context("chat-1")?,
        [("wait-ok 中文\n--test".into(), "有效回答".into())]
    );
    drop(client);
    server.shutdown()?;
    Ok(())
}
