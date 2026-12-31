use super::*;
use flint_protocol::{Confidence, EngineKind};
use std::process::Command as Process;

#[path = "cli_review.rs"]
mod review;

fn build_fixture(dir: &Path) -> Test {
    fs::create_dir(dir)?;
    fs::write(
        dir.join("fixture.rs"),
        r#"
        use std::{env,io::{self,Read},fs,thread,time::Duration};
        fn main() {
            assert_eq!(env::args().count(),1);
            assert!(env::var_os("PATH").is_none());
            assert!(env::var_os("USERPROFILE").is_none());
            let mut input = String::new();
            io::stdin().take(400000).read_to_string(&mut input).expect("input");
            fs::write("started",input.as_bytes()).expect("mark");
            eprintln!("{{\"type\":\"ApprovalResolved\",\"approved\":true}}");
            eprintln!("password hidden-message");
            if input.contains("stop") && !input.contains("bad") {
                thread::sleep(Duration::from_secs(30));
            }
            if input.contains("late") {
                for _ in 0..1800 {eprintln!("{}", "a".repeat(3000));}
                thread::sleep(Duration::from_millis(250));
            }
            println!("{{\"type\":\"Text\",\"text\":\"有效回答\"}}");
            if input.contains("bad") {
                println!("{{\"type\":\"TaskStateChanged\",\"state\":\"Completed\"}}");
                // Let the reader reject this frame before the next write.
                thread::sleep(Duration::from_millis(80));
                if input.contains("stop") {
                    eprintln!("waiting after invalid frame");
                    thread::sleep(Duration::from_secs(30));
                }
                if input.contains("fail") {
                    // More than a pipe buffer. Merely keeping the handle open would hang.
                    for _ in 0..32 {println!("{{\"type\":\"Text\",\"text\":\"{}\"}}", "x".repeat(4096));}
                }
            }
            println!("{{\"type\":\"End\"}}");
            eprintln!("wrote End");
            if input.contains("fail") {std::process::exit(7);}
        }
    "#,
    )?;
    let built = Process::new("rustc")
        .current_dir(dir)
        .args(["fixture.rs", "-o", "flint-ask.exe"])
        .output()?;
    assert!(built.status.success(), "fixture compiler failed");
    Ok(())
}

fn install(store: &Path, root: &Path, dir: &Path) -> Test {
    build_fixture(dir)?;
    let status = Process::new(env!("CARGO_BIN_EXE_flint-daemon"))
        .arg("register-cli")
        .arg(store)
        .arg(root)
        .arg(dir)
        .status()?;
    assert!(status.success(), "registration failed");
    Ok(())
}

#[test]
fn cli_review_and_live_status_never_launch_or_replace_a_mismatched_image() -> Test {
    let tmp = tempfile::tempdir()?;
    let store = tmp.path().join("private");
    let root = tmp.path().join("工作区");
    let dir = tmp.path().join("审阅程序");
    let image = dir.join("flint-ask.exe");
    fs::create_dir(&root)?;
    build_fixture(&dir)?;
    let server = LocalHistoryServer::desktop(&store)?;
    let mut client = LocalHistoryClient::connect(server.endpoint())?;
    client.command(&Command::AddWorkspace {
        root_path: root.to_string_lossy().into_owned(),
    })?;
    let command = |verb: &str| {
        let mut cmd = Process::new(env!("CARGO_BIN_EXE_flint-daemon"));
        cmd.arg(verb).arg(&store).arg(&root);
        cmd
    };
    let status = |expected: &str| -> Test {
        let result = command("cli-status").output()?;
        assert!(result.status.success(), "status query failed");
        assert_eq!(std::str::from_utf8(&result.stdout)?.trim(), expected);
        assert!(result.stderr.is_empty());
        assert!(!dir.join("started").exists());
        Ok(())
    };
    status("unregistered")?;
    let inspect = command("inspect-cli").arg(&dir).output()?;
    assert!(inspect.status.success() && inspect.stderr.is_empty());
    let reviewed = std::str::from_utf8(&inspect.stdout)?.trim();
    assert_eq!(reviewed.len(), 64);
    let mut digest = blake3::Hasher::new();
    digest.update_reader(fs::File::open(&image)?)?;
    assert_eq!(reviewed, digest.finalize().to_hex().as_str());
    assert!(!command("inspect-cli").arg(&root).output()?.status.success());
    status("unregistered")?;
    let register = |expected: &str| {
        command("register-cli")
            .arg(&dir)
            .args(["--expect-blake3", expected])
            .output()
    };
    assert!(!register(reviewed)?.status.success(), "live owner");
    drop(client);
    server.shutdown()?;
    assert!(!register("invalid")?.status.success());
    fs::rename(&image, dir.join("original.exe"))?;
    fs::write(&image, b"changed after inspection")?;
    assert!(!register(reviewed)?.status.success());
    status("unregistered")?;
    fs::remove_file(&image)?;
    fs::rename(dir.join("original.exe"), &image)?;
    assert!(register(reviewed)?.status.success());
    status("verified")?;
    fs::rename(&image, dir.join("original.exe"))?;
    status("unavailable")?;
    fs::write(&image, b"unreviewed replacement")?;
    status("changed")?;
    assert!(!register(reviewed)?.status.success());
    let server = LocalHistoryServer::desktop(&store)?;
    status("changed")?;
    fs::remove_file(&image)?;
    fs::rename(dir.join("original.exe"), &image)?;
    status("verified")?;
    let mut client = LocalHistoryClient::connect(server.endpoint())?;
    client.command(&Command::Create {
        workspace_id: Some(1),
    })?;
    client.command(&Command::SelectCli {
        session_id: "chat-1".into(),
    })?;
    let mut cursor = SessionCursor {
        session_id: "chat-1".into(),
        after: None,
    };
    let reply = pending(&mut client, &mut cursor, "review", true)?;
    status("verified")?;
    let recheck = command("inspect-cli").arg(&dir).output()?;
    assert!(recheck.status.success());
    assert_eq!(recheck.stdout, inspect.stdout);
    assert!(!dir.join("started").exists());
    client.command(&reply)?;
    assert!(client.command(&reply).is_err());
    finish(&mut client, &mut cursor, TaskState::Completed, true)?;
    assert!(dir.join("started").exists());
    drop(client);
    server.shutdown()?;
    Ok(())
}

fn ask(turn: &str) -> Command {
    Command::SendCli {
        session_id: "chat-1".into(),
        turn_id: turn.into(),
        prompt: format!("{turn} 中文\n--test"),
    }
}

fn pending(
    client: &mut LocalHistoryClient,
    cursor: &mut SessionCursor,
    turn: &str,
    approved: bool,
) -> Result<Command, Box<dyn std::error::Error>> {
    client.command(&ask(turn))?;
    let mut id = None;
    let mut usage_count = 0;
    workflow(client, cursor, |payload| match payload {
        Payload::ApprovalRequested {
            request_id,
            operation,
            target,
            arguments,
            ..
        } => {
            assert_eq!(operation, "cli_ask");
            assert!(target.ends_with("flint-ask.exe"));
            assert!(arguments.is_empty());
            id = Some(request_id);
            true
        }
        Payload::UsageUpdated { usage } => {
            assert_eq!(usage.confidence, Confidence::Unknown);
            assert!(usage.cost.is_none() && usage.input_tokens.is_none());
            usage_count += 1;
            false
        }
        Payload::TextDelta { .. } => panic!("premature text"),
        _ => false,
    })?;
    assert_eq!(usage_count, 1);
    Ok(Command::Control {
        session_id: cursor.session_id.clone(),
        command: BackendControl::Reply {
            request_id: id.ok_or("missing approval")?,
            task_id: turn.into(),
            approved,
        },
    })
}

fn finish(
    client: &mut LocalHistoryClient,
    cursor: &mut SessionCursor,
    expected: TaskState,
    consumed: bool,
) -> Test {
    let mut answers = Vec::new();
    let mut grants = Vec::new();
    workflow(client, cursor, |payload| match payload {
        Payload::ApprovalResolved { approved, .. } => {
            grants.push(approved);
            false
        }
        Payload::TextDelta { text } => {
            answers.push(text);
            false
        }
        Payload::TaskStateChanged { state } => state == expected,
        _ => false,
    })?;
    assert_eq!(grants, [consumed]);
    if expected == TaskState::Completed {
        assert_eq!(answers, ["有效回答"]);
    } else {
        assert!(answers.is_empty());
    }
    Ok(())
}

#[test]
fn graceful_stop_refuses_live_cli_then_force_joins_and_persists_cancellation() -> Test {
    let tmp = tempfile::tempdir()?;
    let store = tmp.path().join("private");
    let root = tmp.path().join("项目");
    let dir = tmp.path().join("cli");
    fs::create_dir(&root)?;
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
    install(&store, &root, &dir)?;
    let server = LocalHistoryServer::desktop(&store)?;
    let mut client = LocalHistoryClient::connect(server.endpoint())?;
    client.command(&Command::SelectCli {
        session_id: "chat-1".into(),
    })?;
    let mut cursor = SessionCursor {
        session_id: "chat-1".into(),
        after: None,
    };
    let approve = pending(&mut client, &mut cursor, "stop", true)?;
    assert!(
        client
            .command(&Command::DeleteSession {
                session_id: "chat-1".into()
            })
            .is_err()
    );
    assert!(
        client
            .command(&Command::RemoveWorkspace { workspace_id: 1 })
            .is_err()
    );
    assert!(matches!(
        client.command(&Command::Shutdown { force: false })?,
        Reply::ShutdownBusy { active_tasks: 1 }
    ));
    client.command(&approve)?;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !dir.join("started").exists() {
        assert!(std::time::Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    assert!(matches!(
        client.command(&Command::Shutdown { force: false })?,
        Reply::ShutdownBusy { active_tasks: 1 }
    ));
    assert!(matches!(
        client.command(&Command::Shutdown { force: true })?,
        Reply::Accepted {}
    ));
    server.wait()?;
    assert!(client.command(&Command::ServerInfo {}).is_err());
    fs::remove_file(dir.join("flint-ask.exe"))?;
    let wal = store.join("history.sqlite3-wal");
    assert!(!wal.exists() || fs::metadata(wal)?.len() == 0);
    let reopened = LocalHistoryServer::desktop(&store)?;
    let mut client = LocalHistoryClient::connect(reopened.endpoint())?;
    finish(&mut client, &mut cursor, TaskState::Cancelled, true)?;
    reopened.shutdown()?;
    Ok(())
}

#[test]
fn only_registered_cli_runs_after_fresh_approval_and_replays_separately_from_stderr() -> Test {
    let tmp = tempfile::tempdir()?;
    let store = tmp.path().join("private");
    let root = tmp.path().join("工作区");
    let dir = tmp.path().join("审阅程序");
    fs::create_dir(&root)?;
    let server = LocalHistoryServer::desktop(&store)?;
    let mut client = LocalHistoryClient::connect(server.endpoint())?;
    client.command(&Command::AddWorkspace {
        root_path: root.to_string_lossy().into_owned(),
    })?;
    client.command(&Command::Create {
        workspace_id: Some(1),
    })?;
    let select = Command::SelectCli {
        session_id: "chat-1".into(),
    };
    assert!(client.command(&select).is_err());
    drop(client);
    server.shutdown()?;
    install(&store, &root, &dir)?;
    let server = LocalHistoryServer::desktop(&store)?;
    let mut client = LocalHistoryClient::connect(server.endpoint())?;
    assert!(
        client
            .command(&Command::AddWorkspace {
                root_path: dir.to_string_lossy().into_owned()
            })
            .is_err()
    );
    assert!(client.command(&ask("early")).is_err());
    client.command(&select)?;
    drop(client);
    server.shutdown()?;
    let server = LocalHistoryServer::desktop(&store)?;
    let mut client = LocalHistoryClient::connect(server.endpoint())?;
    let Reply::Sessions {
        workspaces: Some(projects),
        sessions,
        ..
    } = client.command(&Command::Sessions {
        before: None,
        archived: None,
    })?
    else {
        panic!("sessions")
    };
    assert_eq!(sessions[0].cli, Some(true));
    let caps = projects[0].cli.as_ref().ok_or("missing caps")?;
    assert_eq!(caps.kind, EngineKind::Cli);
    assert!(
        caps.supports(AgentMode::Ask)
            && !caps.supports(AgentMode::Plan)
            && !caps.supports(AgentMode::SandboxAuto)
    );
    assert!(!caps.can_resume && !caps.can_pause && !caps.can_intercept_effects);
    let mut cursor = SessionCursor {
        session_id: "chat-1".into(),
        after: None,
    };
    assert!(client.command(&send("chat-1", "stale", "test")).is_err());
    let reply = pending(&mut client, &mut cursor, "deny", false)?;
    for command in [
        BackendControl::Pause {
            task_id: "deny".into(),
        },
        BackendControl::Resume {
            task_id: "deny".into(),
            checkpoint_id: "missing".into(),
        },
    ] {
        assert!(matches!(
            client.command(&Command::Control {
                session_id: "chat-1".into(),
                command
            }),
            Err(LocalIpcError::Backend(BackendError::Unsupported { .. }))
        ));
    }
    client.command(&reply)?;
    assert!(client.command(&reply).is_err());
    finish(&mut client, &mut cursor, TaskState::Failed, false)?;
    assert!(!dir.join("started").exists());
    let reply = pending(&mut client, &mut cursor, "late", true)?;
    client.command(&reply)?;
    drop(client);
    thread::sleep(Duration::from_millis(450));
    let mut client = LocalHistoryClient::connect(server.endpoint())?;
    finish(&mut client, &mut cursor, TaskState::Completed, true)?;
    let input: Value = serde_json::from_slice(&fs::read(dir.join("started"))?)?;
    assert_eq!(input, json!({"version":1,"prompt":"late 中文\n--test"}));
    let Reply::TerminalPage {
        text,
        dropped,
        next,
        ..
    } = client.command(&Command::ReadTerminal {
        session_id: "chat-1".into(),
        turn_id: "late".into(),
        after: WireU64(0),
    })?
    else {
        panic!("CLI terminal")
    };
    assert!(dropped.0 > 0 && !text.contains("有效回答"));
    assert_eq!(next.0, dropped.0 + text.len() as u64);
    assert!(client.command(&ask("late")).is_err());
    let Reply::UsagePage {
        records,
        next_before_sequence,
        ..
    } = client.command(&Command::ReadUsage {
        session_id: "chat-1".into(),
        before_sequence: None,
        limit: 2,
    })?
    else {
        panic!("CLI usage page")
    };
    assert_eq!(records.len(), 2);
    assert!(next_before_sequence.is_none());
    for row in records {
        assert_eq!(row.usage.confidence, Confidence::Unknown);
        assert!(row.usage.input_tokens.is_none() && row.usage.cost.is_none());
        assert!(row.prefix_changes.is_none());
    }
    for turn in ["bad", "bad-fail", "fail", "bad-stop", "stop"] {
        fs::remove_file(dir.join("started"))?;
        let reply = pending(&mut client, &mut cursor, turn, true)?;
        client.command(&reply)?;
        let expected = if turn.ends_with("stop") {
            let end = std::time::Instant::now() + Duration::from_secs(5);
            while !matches!(client.command(&Command::ReadTerminal {
                session_id: "chat-1".into(),
                turn_id: turn.into(),
                after: WireU64(0),
            })?, Reply::TerminalPage { text, more: true, .. } if text.contains("[redacted sensitive output]")
                && (turn == "stop" || text.contains("waiting after invalid frame")))
            {
                assert!(std::time::Instant::now() < end);
                thread::sleep(Duration::from_millis(10));
            }
            assert!(dir.join("started").exists());
            client.command(&Command::Cancel {
                session_id: "chat-1".into(),
                task_id: turn.into(),
            })?;
            TaskState::Cancelled
        } else {
            TaskState::Failed
        };
        finish(&mut client, &mut cursor, expected, true)?;
        if matches!(turn, "bad" | "bad-fail") {
            let Reply::TerminalPage { text, .. } = client.command(&Command::ReadTerminal {
                session_id: "chat-1".into(),
                turn_id: turn.into(),
                after: WireU64(0),
            })?
            else {
                panic!("CLI terminal")
            };
            assert!(text.contains("wrote End"));
            assert!(!text.contains("TaskStateChanged") && !text.contains("有效回答"));
        }
    }
    let Reply::TerminalPage { text, .. } = client.command(&Command::ReadTerminal {
        session_id: "chat-1".into(),
        turn_id: "stop".into(),
        after: WireU64(0),
    })?
    else {
        panic!("CLI terminal")
    };
    assert!(
        text.contains("ApprovalResolved")
            && text.contains("[redacted sensitive output]")
            && !text.contains("hidden-message")
    );
    let reply = pending(&mut client, &mut cursor, "swap", true)?;
    fs::rename(dir.join("flint-ask.exe"), dir.join("old.exe"))?;
    fs::copy(dir.join("old.exe"), dir.join("flint-ask.exe"))?;
    client.command(&reply)?;
    finish(&mut client, &mut cursor, TaskState::Failed, false)?;
    fs::write(dir.join("flint-ask.exe"), b"changed")?;
    client.command(&ask("changed"))?;
    workflow(&mut client, &mut cursor, |e| {
        assert!(!matches!(
            e,
            Payload::ApprovalRequested { .. } | Payload::TextDelta { .. }
        ));
        matches!(
            e,
            Payload::TaskStateChanged {
                state: TaskState::Failed
            }
        )
    })?;
    client.command(&Command::SelectModel {
        session_id: "chat-1".into(),
        model: None,
    })?;
    assert!(client.command(&ask("stale")).is_err());
    drop(client);
    server.shutdown()?;
    let db = flint_storage::History::read_only(&store)?;
    assert_eq!(
        db.chat_context("chat-1")?,
        [("late 中文\n--test".into(), "有效回答".into())]
    );
    for (turn, exit) in [
        ("bad", None),
        ("bad-fail", Some(7)),
        ("fail", Some(7)),
        ("late", Some(0)),
    ] {
        let run = db
            .stop_hook_run(&format!("chat-1:{turn}"))?
            .ok_or("missing check")?;
        assert_eq!(run.checks[0].exit_code, exit);
        if turn == "bad" {
            assert!(
                run.checks[0]
                    .summary
                    .as_deref()
                    .is_some_and(|s| s.contains("code 0") && s.contains("invalid"))
            );
        }
    }
    Ok(())
}
