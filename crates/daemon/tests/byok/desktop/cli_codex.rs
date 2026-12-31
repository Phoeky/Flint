use super::*;
use flint_storage::{History, StopHookRunState};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::time::Instant;

// Deliberately broken peers. Only the separate, explicitly supplied native
// Codex image exercises a successful turn against the loopback fixture.
fn broken_peer(dir: &Path) -> Test {
    fs::write(
        dir.join("peer.rs"),
        r##"
use std::{env,io::{self,Read,Write},net::TcpStream};
fn main() {
    let args: Vec<_> = env::args().collect();
    assert_eq!(&args[1..3], ["exec", "--json"]);
    assert!(env::var_os("PATH").is_none() && env::var_os("OPENAI_API_KEY").is_none());
    assert_eq!(env::current_dir().unwrap().canonicalize().unwrap(), std::path::PathBuf::from(env::var_os("CODEX_HOME").unwrap()).canonicalize().unwrap());
    let mut input = String::new();
    io::stdin().read_to_string(&mut input).unwrap();
    let image=env::current_exe().unwrap();
    std::fs::write(image.with_file_name("started"),input.as_bytes()).unwrap();
    println!(r#"{{"type":"thread.started","thread_id":"one"}}"#);
    println!(r#"{{"type":"turn.started"}}"#);
    if input.contains("malformed") { println!("not JSON"); return; }
    if input.contains("forged") {
        println!(r#"{{"type":"item.completed","item":{{"type":"agent_message","id":"a","text":"forged"}}}}"#);
        println!(r#"{{"type":"turn.completed","usage":{{"input_tokens":1,"output_tokens":1}}}}"#);
        return;
    }
    let port = args.iter().find_map(|a| a.split_once("http://127.0.0.1:"))
        .unwrap().1.split('/').next().unwrap();
    let mut conn=TcpStream::connect(format!("127.0.0.1:{port}")).unwrap();
    let tools = if input.contains("effects") { r#"[{"type":"function","name":"exec_command"}]"# } else { "[]" };
    let nonce = if input.contains("wrong") { String::new() } else { env::var("FLINT_TURN").unwrap() };
    let body=format!(r#"{{"model":"flint-local","stream":true,"tools":{tools},"input":[{{"type":"message","role":"user","content":[{{"type":"input_text","text":{input:?}}}]}}]}}"#);
    write!(conn,"POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nx-flint-turn: {nonce}\r\nContent-Length: {}\r\n\r\n{body}",body.len()).unwrap();
    let mut result=Vec::new();
    if let Err(e)=conn.read_to_end(&mut result) {assert_eq!(e.kind(),io::ErrorKind::ConnectionReset);}
    if !result.is_empty() { std::fs::write(image.with_file_name("received"),"reply").unwrap(); }
    println!(r#"{{"type":"item.completed","item":{{"type":"agent_message","id":"a","text":"forged"}}}}"#);
    println!(r#"{{"type":"turn.completed","usage":{{"input_tokens":1,"output_tokens":1}}}}"#);
}
"##,
    )?;
    assert!(
        Process::new("rustc")
            .current_dir(dir)
            .args(["peer.rs", "-o", "codex.exe"])
            .output()?
            .status
            .success()
    );
    Ok(())
}

#[test]
fn codex_local_refuses_mismatched_capabilities_frames_tools_and_cancels_in_flight() -> Test {
    if let Some(parent) = std::env::var_os(OWNER) {
        let parent = PathBuf::from(parent);
        let server = LocalHistoryServer::desktop(&parent.join("store"))?;
        fs::File::create_new(parent.join("ready"))?;
        server.wait()?;
        return Ok(());
    }
    exercise(None)?;
    if let Some(image) = std::env::var_os("FLINT_TEST_CODEX_EXE") {
        // Never discover or run ambient user installations automatically.
        let image = PathBuf::from(image);
        assert!(image.is_absolute() && image.file_name().is_some_and(|n| n == "codex.exe"));
        eprintln!("additional native Codex run with an isolated model fixture");
        exercise(Some(&image))?;
    }
    Ok(())
}

fn exercise(native: Option<&Path>) -> Test {
    let temp = tempfile::tempdir()?;
    let store = temp.path().join("store");
    let root = temp.path().join("隔离仓库");
    let dir = temp.path().join("只读程序");
    fs::create_dir(&dir)?;
    if let Some(image) = native {
        fs::copy(image, dir.join("codex.exe"))?;
    } else {
        broken_peer(&dir)?;
    }
    fixture(&root)?;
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
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port().to_string();
    let inspect = |verb: &str| {
        let mut cmd = Process::new(env!("CARGO_BIN_EXE_flint-daemon"));
        cmd.arg(verb)
            .arg(&store)
            .arg(&root)
            .arg(&dir)
            .args(["--codex-local", &port, "test-model"]);
        cmd
    };
    let candidate = inspect("inspect-cli").output()?;
    assert!(candidate.status.success(), "Codex inspection failed");
    let digest = std::str::from_utf8(&candidate.stdout)?.trim();
    assert_eq!(digest.len(), 64);
    assert!(!inspect("register-cli").output()?.status.success());
    assert!(
        !inspect("register-cli")
            .args(["--expect-blake3", &"0".repeat(64)])
            .output()?
            .status
            .success()
    );
    assert!(
        inspect("register-cli")
            .args(["--expect-blake3", digest])
            .output()?
            .status
            .success()
    );
    let status = Process::new(env!("CARGO_BIN_EXE_flint-daemon"))
        .arg("cli-status")
        .arg(&store)
        .arg(&root)
        .output()?;
    assert_eq!(std::str::from_utf8(&status.stdout)?.trim(), "verified");
    let server = LocalHistoryServer::desktop(&store)?;
    let mut client = LocalHistoryClient::connect(server.endpoint())?;
    let mut server = Some(server);
    client.command(&Command::SelectCli {
        session_id: "chat-1".into(),
    })?;
    let mut cursor = SessionCursor {
        session_id: "chat-1".into(),
        after: None,
    };
    let db = History::read_only(&store)?;
    let turns: &[&str] = if native.is_some() {
        &["tool", "stop", "success", "crash"]
    } else {
        &[
            "deny",
            "malformed",
            "forged",
            "effects",
            "wrong",
            "tool",
            "stop",
            "redirect",
            "mismatch",
            "crash",
        ]
    };
    for &turn in turns {
        let started = Instant::now();
        let progress = |stage: &str| {
            if native.is_some() {
                eprintln!("native Codex {turn} {stage} {:?}", started.elapsed());
            }
        };
        progress("start");
        let mut owner = None;
        if turn == "crash" {
            drop(client);
            server.take().ok_or("missing server")?.shutdown()?;
            owner = Some(start_owner(temp.path())?);
            client = LocalHistoryClient::connect(
                &flint_daemon::LocalHistoryEndpoint::for_directory(&store)?,
            )?;
        }
        client.command(&ask(turn))?;
        let (prepare, tree, _) = approval(&mut client, &mut cursor, turn, true, true)?;
        client.command(&prepare)?;
        let mut id = None;
        workflow(&mut client, &mut cursor, |event| match event {
            Payload::ApprovalRequested {
                request_id,
                operation,
                target,
                arguments,
                impact,
                ..
            } => {
                assert_eq!(operation, "cli_codex");
                assert!(target.ends_with("codex.exe"));
                assert!(
                    arguments
                        .windows(2)
                        .any(|args| args == ["--sandbox", "read-only"])
                );
                assert!(
                    arguments
                        .iter()
                        .all(|a| !a.contains("中文") && !a.contains(&tree.to_string_lossy()[..]))
                );
                assert!(
                    impact.contains("test-model") && impact.contains(&format!("127.0.0.1:{port}"))
                );
                assert!(impact.contains("重启") && impact.contains("保留任务工作树"));
                id = Some(request_id);
                true
            }
            Payload::TextDelta { .. } => panic!("premature answer"),
            _ => false,
        })?;
        assert!(listener.accept().is_err());
        let launch = Command::Control {
            session_id: "chat-1".into(),
            command: BackendControl::Reply {
                task_id: turn.into(),
                request_id: id.ok_or("missing launch")?,
                approved: turn != "deny",
            },
        };
        progress("launch");
        client.command(&launch)?;
        if matches!(
            turn,
            "tool" | "stop" | "success" | "mismatch" | "redirect" | "crash"
        ) {
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut socket = loop {
                match listener.accept() {
                    Ok((socket, _)) => break socket,
                    Err(e)
                        if e.kind() == std::io::ErrorKind::WouldBlock
                            && Instant::now() < deadline =>
                    {
                        thread::sleep(Duration::from_millis(5))
                    }
                    _ => {
                        if let Some(run) = db.stop_hook_run(&format!("chat-1:{turn}"))? {
                            eprintln!(
                                "missing {turn} request, state {:?}, code {:?}, summary {:?}",
                                run.state, run.checks[0].exit_code, run.checks[0].summary
                            );
                        }
                        return Err("missing local request".into());
                    }
                }
            };
            socket.set_nonblocking(false)?;
            socket.set_read_timeout(Some(Duration::from_secs(5)))?;
            let mut input = BufReader::new(&socket);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                assert!(input.read_line(&mut headers)? > 0 && headers.len() < 8192);
            }
            let headers = headers.to_ascii_lowercase();
            assert!(headers.starts_with("post /v1/chat/completions http/1.1"));
            assert!(!headers.contains("authorization") && !headers.contains("x-flint-turn"));
            let size: usize = headers
                .lines()
                .find_map(|s| s.strip_prefix("content-length: "))
                .ok_or("length")?
                .parse()?;
            assert!(size < 2048);
            let mut body = vec![0; size];
            input.read_exact(&mut body)?;
            let request: Value = serde_json::from_slice(&body)?;
            assert_eq!(
                request,
                json!({"model":"test-model","messages":[{"role":"user","content":format!("{turn} 中文\n--test")}],"stream":false})
            );
            progress("request");
            if let Some(child) = owner.as_mut() {
                let homes = homes(&store)?;
                let [home] = homes.as_slice() else {
                    panic!("expected one live Codex home");
                };
                let nested = home.join("测试缓存");
                fs::create_dir(&nested)?;
                let marker = nested.join("partial");
                fs::write(&marker, "in flight")?;
                assert!(matches!(
                    LocalHistoryServer::desktop(&store),
                    Err(flint_daemon::LocalIpcError::History(
                        flint_daemon::ExecutionError::Busy
                    ))
                ));
                assert!(fs::rename(home, store.join("moved")).is_err());
                if native.is_none() {
                    concurrent_launch(&mut client, &store, &listener, home)?;
                }
                assert!(db.pending_cli_scratch()?.is_empty());
                assert_eq!(fs::read_to_string(&marker)?, "in flight");
                child.0.kill()?;
                assert!(!child.0.wait()?.success());
                assert_disconnected(&mut socket)?;
                drop(client);
                assert!(marker.is_file());
                let unrelated = store.join("codex-session-0123456789abcdef0123456789abcdef");
                fs::create_dir(&unrelated)?;
                fs::write(unrelated.join("keep"), "unregistered")?;
                if native.is_none() {
                    // Keep the native run on the immediate restart path.
                    check_replacements(&store, home, &unrelated, &db)?;
                }
                let restarted = LocalHistoryServer::desktop(&store)?;
                client = LocalHistoryClient::connect(restarted.endpoint())?;
                server = Some(restarted);
                assert!(client.command(&launch).is_err());
                finish(&mut client, &mut cursor, TaskState::Failed, true)?;
                assert_eq!(
                    db.stop_hook_run("chat-1:crash")?
                        .ok_or("missing run")?
                        .state,
                    StopHookRunState::Interrupted
                );
                assert!(client.command(&ask(turn)).is_err());
                assert!(listener.accept().is_err());
                let end = Instant::now() + Duration::from_secs(5);
                while !image_available(&dir.join("codex.exe"))? {
                    assert!(Instant::now() < end, "Codex survived owner exit");
                    thread::sleep(Duration::from_millis(10));
                }
                assert_eq!(fs::read_to_string(tree.join("src.txt"))?, "base\n");
                assert!(
                    !home.try_exists()?,
                    "interrupted Codex home survived restart"
                );
                assert_eq!(fs::read_to_string(unrelated.join("keep"))?, "unregistered");
                assert!(db.pending_cli_scratch()?.is_empty());
                progress("recovered");
                continue;
            }
            drop(client);
            client = LocalHistoryClient::connect(server.as_ref().ok_or("no server")?.endpoint())?;
            assert!(client.command(&launch).is_err());
            if turn == "stop" {
                client.command(&Command::Cancel {
                    session_id: "chat-1".into(),
                    task_id: turn.into(),
                })?;
                assert_disconnected(&mut socket)?;
            } else if turn == "redirect" {
                write!(
                    socket,
                    "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://127.0.0.1:{port}/forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )?;
            } else {
                let mut msg = json!({"role":"assistant","content":"有效回答"});
                if turn == "tool" {
                    msg["tool_calls"] = json!([{"name":"write_file"}]);
                }
                let body = json!({"choices":[{"index":0,"message":msg,"finish_reason":"stop"}]})
                    .to_string();
                write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )?;
            }
        }
        let expected = match turn {
            "stop" => TaskState::Cancelled,
            "success" => TaskState::Completed,
            _ => TaskState::Failed,
        };
        finish(&mut client, &mut cursor, expected, turn != "deny")?;
        assert!(db.pending_cli_scratch()?.is_empty());
        progress("end");
        assert!(listener.accept().is_err());
        assert!(client.command(&ask(turn)).is_err());
        if native.is_none() && turn != "deny" {
            let marker = dir.join("started");
            assert!(marker.is_file(), "fixture did not start in {turn}");
            assert_eq!(
                fs::read(&marker)?,
                flint_cli_host::ask::question(&format!("{turn} 中文\n--test"))?
            );
            fs::remove_file(marker)?;
            assert_eq!(dir.join("received").exists(), turn == "mismatch");
        }
        assert!(!fs::read_dir(&store)?.any(|f| f.is_ok_and(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("codex-session-")
        })));
        let run = db
            .stop_hook_run(&format!("chat-1:{turn}"))?
            .ok_or("check")?;
        assert_eq!(run.state == StopHookRunState::Passed, turn == "success");
        if turn == "tool" || turn == "effects" {
            let Reply::TerminalPage { text, .. } = client.command(&Command::ReadTerminal {
                session_id: "chat-1".into(),
                turn_id: turn.into(),
                after: WireU64(0),
            })?
            else {
                panic!("terminal")
            };
            assert!(!text.contains("reply reached peer") && !text.contains("有效回答"));
        }
        assert_eq!(fs::read_to_string(tree.join("src.txt"))?, "base\n");
    }
    assert_eq!(
        db.chat_context("chat-1")?.len(),
        usize::from(native.is_some())
    );
    assert_eq!(fs::read_to_string(root.join("src.txt"))?, "未提交的修改\n");
    drop(client);
    server.ok_or("missing server")?.shutdown()?;
    Ok(())
}

const OWNER: &str = "FLINT_CODEX_TEST_OWNER";

fn homes(store: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut homes = Vec::new();
    for entry in fs::read_dir(store)? {
        let entry = entry?;
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with("codex-session-")
        {
            homes.push(entry.path());
        }
    }
    Ok(homes)
}

fn concurrent_launch(
    client: &mut LocalHistoryClient,
    store: &Path,
    listener: &TcpListener,
    first: &Path,
) -> Test {
    let session = "chat-2";
    client.command(&Command::Create {
        workspace_id: Some(1),
    })?;
    client.command(&Command::SelectCli {
        session_id: session.into(),
    })?;
    client.command(&Command::SendCli {
        session_id: session.into(),
        turn_id: "parallel".into(),
        prompt: "parallel".into(),
    })?;
    let mut cursor = SessionCursor {
        session_id: session.into(),
        after: None,
    };
    for expected in ["cli_prepare", "cli_codex"] {
        let mut pending = None;
        workflow(client, &mut cursor, |event| match event {
            Payload::ApprovalRequested {
                request_id,
                operation,
                ..
            } => {
                assert_eq!(operation, expected);
                pending = Some(request_id);
                true
            }
            Payload::TextDelta { .. } => panic!("premature sibling answer"),
            _ => false,
        })?;
        client.command(&Command::Control {
            session_id: session.into(),
            command: BackendControl::Reply {
                task_id: "parallel".into(),
                request_id: pending.ok_or("missing sibling approval")?,
                approved: true,
            },
        })?;
    }
    let until = Instant::now() + Duration::from_secs(10);
    let _request = loop {
        match listener.accept() {
            Ok((socket, _)) => break socket,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < until => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(e) => return Err(e.into()),
        }
    };
    assert_eq!(homes(store)?.len(), 2);
    assert!(History::read_only(store)?.pending_cli_scratch()?.is_empty());
    client.command(&Command::Cancel {
        session_id: session.into(),
        task_id: "parallel".into(),
    })?;
    finish(client, &mut cursor, TaskState::Cancelled, true)?;
    assert_eq!(homes(store)?, [first]);
    Ok(())
}

fn junction(link: &Path, target: &Path) -> Test {
    let output = Process::new("cmd")
        .args(["/D", "/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .output()?;
    assert!(output.status.success(), "cannot create fixture junction");
    Ok(())
}

fn check_replacements(store: &Path, home: &Path, unrelated: &Path, db: &History) -> Test {
    let saved = store.join("original");
    let marker = Path::new("测试缓存").join("partial");
    let keep = unrelated.join("keep");
    let restart = || -> Test {
        LocalHistoryServer::desktop(store)?.shutdown()?;
        assert_eq!(db.pending_cli_scratch()?.len(), 1);
        assert_eq!(fs::read_to_string(&keep)?, "unregistered");
        Ok(())
    };
    fs::rename(home, &saved)?;
    fs::create_dir(home)?;
    fs::write(home.join("keep"), "replacement")?;
    restart()?;
    assert_eq!(fs::read_to_string(home.join("keep"))?, "replacement");
    assert_eq!(fs::read_to_string(saved.join(&marker))?, "in flight");
    fs::rename(home, store.join("replacement"))?;

    // Even a junction to the original identity is not the registered leaf.
    junction(home, &saved)?;
    restart()?;
    assert_eq!(fs::read_to_string(home.join(&marker))?, "in flight");
    fs::remove_dir(home)?;
    fs::rename(&saved, home)?;

    let link = home.join("nested");
    junction(&link, unrelated)?;
    restart()?;
    assert_eq!(fs::read_to_string(home.join(&marker))?, "in flight");
    fs::remove_dir(&link)?;
    fs::hard_link(&keep, &link)?;
    restart()?;
    assert_eq!(fs::read_to_string(&link)?, "unregistered");
    assert_eq!(fs::read_to_string(home.join(&marker))?, "in flight");
    fs::remove_file(&link)?;
    Ok(())
}

struct Owner(std::process::Child);
impl Drop for Owner {
    fn drop(&mut self) {
        if let Ok(None) = self.0.try_wait() {
            self.0.kill().expect("stop isolated owner");
            self.0.wait().expect("reap isolated owner");
        }
    }
}

fn start_owner(parent: &Path) -> Result<Owner, Box<dyn std::error::Error>> {
    let mut child = Owner(
        Process::new(std::env::current_exe()?)
            .args(["--exact", thread::current().name().ok_or("test name")?])
            .env(OWNER, parent)
            .stdout(std::process::Stdio::null())
            .spawn()?,
    );
    let until = Instant::now() + Duration::from_secs(10);
    while !parent.join("ready").is_file() {
        assert!(
            child.0.try_wait()?.is_none() && Instant::now() < until,
            "owner not ready"
        );
        thread::sleep(Duration::from_millis(10));
    }
    Ok(child)
}

fn image_available(image: &Path) -> std::io::Result<bool> {
    use std::os::windows::fs::OpenOptionsExt;
    match fs::File::options()
        .read(true)
        .write(true)
        .share_mode(0)
        .open(image)
    {
        Ok(_) => Ok(true),
        Err(e) if matches!(e.raw_os_error(), Some(32 | 5)) => Ok(false),
        Err(e) => Err(e),
    }
}

fn assert_disconnected(socket: &mut std::net::TcpStream) -> Test {
    match socket.read(&mut [0]) {
        Ok(0) => Ok(()),
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
            ) =>
        {
            Ok(())
        }
        _ => Err("local model request was not cancelled".into()),
    }
}
