use flint_core::{
    CancellationToken, NativeToolContext, PermissionReason, WebFetchRequest, WebFetchResult,
    WebToolContext, WebToolError, WebToolOutcome, execute_web_fetch,
};
use flint_protocol::AgentMode;
use flint_storage::{History, PermissionRequestRecord, PermissionRequestState};
use std::{
    error::Error,
    fs, io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    time::timeout,
};

type Test<T = ()> = Result<T, Box<dyn Error>>;
type Outcome<T> = Result<WebToolOutcome<T>, WebToolError>;

struct Fixture {
    root: PathBuf,
    history: PathBuf,
    listener: TcpListener,
    cancel: CancellationToken,
}

impl Fixture {
    async fn new() -> Test<Self> {
        static ID: AtomicUsize = AtomicUsize::new(0);
        let tmp = Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .ok_or("missing workspace")?
            .join("TMP");
        fs::create_dir_all(&tmp)?;
        let root = tmp.join(format!(
            "web-tools-{}-{}",
            std::process::id(),
            ID.fetch_add(1, Ordering::Relaxed)
        ));
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        fs::create_dir(&root)?;
        Ok(Self {
            history: root.join("history"),
            root,
            listener,
            cancel: CancellationToken::new(),
        })
    }

    fn context<'a>(&'a self, native: &'a NativeToolContext<'a>) -> WebToolContext<'a> {
        WebToolContext {
            native,
            workspace_root: &self.root,
            history_root: &self.history,
            cancellation: &self.cancel,
            browser_executable: None,
        }
    }

    fn request(&self, path: &str) -> WebFetchRequest {
        let addr = self.listener.local_addr().expect("bound fixture");
        let mut request = WebFetchRequest::new(format!("http://{addr}{path}"));
        request.allow_loopback = true;
        request
    }

    async fn accept(&self, expected: &str) -> Test<TcpStream> {
        let (stream, _) = self.listener.accept().await?;
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).await?;
        assert!(line == format!("GET {expected} HTTP/1.1\r\n"));
        loop {
            line.clear();
            if reader.read_line(&mut line).await? == 0 {
                return Err("incomplete HTTP request".into());
            }
            if line == "\r\n" {
                break;
            }
        }
        Ok(reader.into_inner())
    }

    async fn serve(&self, replies: &[(&str, String)]) -> Test {
        for (path, response) in replies {
            let mut stream = self.accept(path).await?;
            if let Err(error) = stream.write_all(response.as_bytes()).await {
                // A capped download may close the socket before the final chunk.
                if !matches!(
                    error.kind(),
                    io::ErrorKind::BrokenPipe
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::ConnectionAborted
                ) {
                    return Err(error.into());
                }
            }
        }
        Ok(())
    }

    async fn exchange<T>(
        &self,
        operation: impl Future<Output = Outcome<T>>,
        replies: &[(&str, String)],
    ) -> Test<Outcome<T>> {
        let (result, served) = timeout(Duration::from_secs(10), async {
            tokio::join!(operation, self.serve(replies))
        })
        .await?;
        served?;
        Ok(result)
    }

    async fn fetch(
        &self,
        request: WebFetchRequest,
        replies: &[(&str, String)],
    ) -> Test<Outcome<WebFetchResult>> {
        let native = native(AgentMode::FullAuto);
        self.exchange(execute_web_fetch(&self.context(&native), request), replies)
            .await
    }

    async fn quiet(&self) {
        assert!(
            timeout(Duration::from_millis(40), self.listener.accept())
                .await
                .is_err()
        );
    }

    fn reply(&self, request: &PermissionRequestRecord, approved: bool) -> Test {
        assert!(History::open(&self.history)?.reply_permission_request(
            &request.request_id,
            "session",
            "task",
            approved,
            request.created_at_ms + 1,
        )?);
        Ok(())
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.root).expect("fixture should have no open handles");
    }
}

fn native<'a>(mode: AgentMode) -> NativeToolContext<'a> {
    NativeToolContext {
        session_id: "session",
        task_id: "task",
        turn_id: "turn",
        call_id: "call",
        mode,
        plan_approved: false,
        approved_plan_scope: &[],
        can_intercept_effects: true,
        approval_request_id: None,
        now_ms: 1000,
        deadline: Instant::now() + Duration::from_secs(20),
        cancellation: Default::default(),
    }
}

fn resume(request: &PermissionRequestRecord) -> NativeToolContext<'_> {
    NativeToolContext {
        approval_request_id: Some(&request.request_id),
        now_ms: request.created_at_ms + 2,
        ..native(AgentMode::SandboxAuto)
    }
}

fn completed<T>(result: Outcome<T>) -> Test<T> {
    let WebToolOutcome::Completed(value) = result? else {
        return Err("expected completion".into());
    };
    Ok(value)
}

fn pending<T>(result: Outcome<T>) -> Test<Box<PermissionRequestRecord>> {
    let WebToolOutcome::AwaitingApproval {
        request,
        redirect: None,
        ..
    } = result?
    else {
        return Err("expected a pending initial approval".into());
    };
    assert_eq!(request.state, PermissionRequestState::Pending);
    Ok(request)
}

fn ok(mime: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn redirect(location: &str) -> String {
    format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\n\r\n")
}

#[tokio::test]
async fn web_tools_readable_html_and_private_metadata() -> Test {
    let f = Fixture::new().await?;
    let html = r#"<!doctype html><html><head><title> A &amp; B </title><style>hidden</style></head>
        <body><h1>Welcome</h1><script>if (a<b) hidden()</ScRiPt>
        <p class="a>b">&lt;tag&gt; &quot;hello&quot; &#39;world&#39;&nbsp;中文</p>
        <noscript>hidden</noscript><svg><svg>hidden</svg></svg>
        <ul><li>One</li><li>Two &#x26; three</li></ul><!-- hidden --></body></html>"#;
    let request = f.request("/page?number=42#section");
    assert_eq!(request.max_bytes, 256 * 1024);
    assert_eq!(request.timeout, Duration::from_secs(15));
    let page = completed(
        f.fetch(
            request,
            &[("/page?number=42", ok("text/html; note=hidden", html))],
        )
        .await?,
    )?;
    assert_eq!(page.status, 200);
    assert_eq!(page.content_type, "text/html");
    assert!(page.final_url == f.request("/page").url);
    assert_eq!(page.title.as_deref(), Some("A & B"));
    assert_eq!(
        page.text,
        "Welcome\n<tag> \"hello\" 'world' 中文\n- One\n- Two & three"
    );
    assert_eq!(page.bytes_read, html.len());
    assert!(!page.truncated);
    Ok(())
}

#[tokio::test]
async fn web_tools_plain_json_chunked_and_hard_limit() -> Test {
    let f = Fixture::new().await?;
    for (mime, body) in [
        ("text/plain", "<p>hi</p>\n\n"),
        ("application/json", "{ \"value\": 1 }\n"),
    ] {
        let mut request = f.request("/");
        request.max_bytes = body.len();
        let result = completed(f.fetch(request, &[("/", ok(mime, body))]).await?)?;
        assert_eq!(result.text, body);
        assert_eq!(result.content_type, mime);
        assert!(!result.truncated);
    }
    let mut request = f.request("/");
    request.max_bytes = 5;
    let response =
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n4\r\ndefg\r\n0\r\n\r\n";
    let page = completed(f.fetch(request, &[("/", response.to_owned())]).await?)?;
    assert!(page.truncated);
    assert_eq!(page.text, "abcde");
    assert_eq!(page.bytes_read, 5);

    let mut request = f.request("/");
    request.max_bytes = usize::MAX;
    request.timeout = Duration::MAX;
    let body = "x".repeat(1024 * 1024 + 1);
    let page = completed(f.fetch(request, &[("/", ok("text/plain", &body))]).await?)?;
    assert!(page.truncated);
    assert_eq!(page.bytes_read, 1024 * 1024);
    assert_eq!(page.text.len(), page.bytes_read);
    Ok(())
}

#[tokio::test]
async fn web_tools_rejects_invalid_and_nonpublic_addresses_before_io() -> Test {
    let f = Fixture::new().await?;
    let caller = native(AgentMode::Ask);
    let context = f.context(&caller);
    for url in [
        "file:///test",
        "ftp://localhost/",
        "javascript:void(0)",
        "http:example.test",
        "https:missing?value=http://ignored.test",
        "http:///missing",
        "http://bad..test",
        "https://-invalid.test",
        "http://localhost:0",
        concat!("http://", "guest", "@", "localhost/"),
        concat!("http://", "@", "localhost/"),
    ] {
        let mut request = WebFetchRequest::new(url);
        request.allow_loopback = true;
        assert!(matches!(
            execute_web_fetch(&context, request).await,
            Err(WebToolError::InvalidUrl)
        ));
    }
    for (allow, hosts) in [
        (
            false,
            &[
                "localhost",
                "localhost.",
                "a.localhost",
                "127.0.0.1",
                "127.1",
                "[::1]",
                "[::ffff:127.0.0.1]",
            ][..],
        ),
        (
            true,
            &[
                "0.0.0.0",
                "0.1.2.3",
                "10.1.2.3",
                "172.16.0.1",
                "172.31.0.1",
                "192.168.1.1",
                "169.254.169.254",
                "168.63.129.16",
                "100.100.100.200",
                "224.0.0.1",
                "0xa000001",
                "[::]",
                "[fe80::1]",
                "[fc00::1]",
                "[fd00::1]",
                "[::ffff:10.0.0.1]",
                "[64:ff9b::a00:1]",
            ][..],
        ),
    ] {
        for host in hosts {
            let mut request = WebFetchRequest::new(format!("http://{host}/"));
            request.allow_loopback = allow;
            assert!(matches!(
                execute_web_fetch(&context, request).await,
                Err(WebToolError::BlockedTarget)
            ));
        }
    }
    assert!(matches!(
        execute_web_fetch(&context, WebFetchRequest::new("https://example.test/")).await,
        Ok(WebToolOutcome::Denied {
            reason: PermissionReason::HighRiskOperation
        })
    ));
    f.quiet().await;
    Ok(())
}

#[tokio::test]
async fn web_tools_validates_every_redirect_and_limits_hops() -> Test {
    let f = Fixture::new().await?;
    let addr = f.listener.local_addr()?;
    let local = format!("http://localhost:{}/done?number=7", addr.port());
    let replies = [
        ("/start", redirect("next")),
        ("/next", redirect(&local)),
        ("/done?number=7", ok("text/plain", "done")),
    ];
    let page = completed(f.fetch(f.request("/start"), &replies).await?)?;
    assert!(page.final_url == local.split('?').next().ok_or("missing URL")?);
    assert_eq!(page.redirects, 2);
    assert_eq!(page.text, "done");
    for location in [
        "http://169.254.169.254/",
        "//192.168.1.1/",
        "http://[fe80::1]/",
    ] {
        let result = f
            .fetch(
                f.request("/"),
                &[("/", redirect("/next")), ("/next", redirect(location))],
            )
            .await?;
        assert!(matches!(result, Err(WebToolError::BlockedTarget)));
    }
    let result = f
        .fetch(f.request("/"), &vec![("/", redirect("/")); 6])
        .await?;
    assert!(matches!(result, Err(WebToolError::RedirectLimit)));
    f.quiet().await;
    Ok(())
}

#[test]
fn web_tools_timeout_while_blocking_pool_is_busy() -> Test {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()?;
    runtime.block_on(async {
        let f = Fixture::new().await?;
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, blocked) = std::sync::mpsc::sync_channel(1);
        let occupied = tokio::task::spawn_blocking(move || {
            started.send(()).expect("test is waiting");
            blocked.recv_timeout(Duration::from_secs(3))
        });
        ready.await?;
        let mut request = f.request("/");
        request.timeout = Duration::from_millis(80);
        let result = timeout(
            Duration::from_secs(1),
            execute_web_fetch(&f.context(&native(AgentMode::FullAuto)), request),
        )
        .await;
        release.send(())?;
        occupied.await??;
        assert!(matches!(result?, Err(WebToolError::TimedOut)));
        f.quiet().await;
        Ok(())
    })
}

#[test]
fn web_tools_dns_progress_with_one_blocking_thread() -> Test {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()?;
    runtime.block_on(async {
        let f = Fixture::new().await?;
        let caller = native(AgentMode::FullAuto);
        let context = f.context(&caller);
        let port = f.listener.local_addr()?.port();
        let mut request = WebFetchRequest::new(format!("http://localhost:{port}/"));
        request.allow_loopback = true;
        request.timeout = Duration::from_secs(4);
        let server = async {
            let mut stream = f.accept("/").await?;
            // While the GET is in flight the only blocking slot must remain
            // available to the OS resolver, including for other requests.
            let mut answers = timeout(
                Duration::from_secs(1),
                tokio::net::lookup_host(("localhost", port)),
            )
            .await??;
            assert!(answers.any(|addr| addr.ip().is_loopback()));
            stream
                .write_all(ok("text/plain", "ready").as_bytes())
                .await?;
            Test::Ok(())
        };
        let (result, served) = timeout(Duration::from_secs(5), async {
            tokio::join!(execute_web_fetch(&context, request), server)
        })
        .await?;
        served?;
        assert_eq!(completed(result)?.text, "ready");
        Ok(())
    })
}

#[tokio::test]
async fn web_tools_cancels_and_times_out_stalled_bodies() -> Test {
    for cancel in [false, true] {
        let f = Fixture::new().await?;
        let caller = native(AgentMode::FullAuto);
        let context = f.context(&caller);
        let mut request = f.request("/");
        request.timeout = if cancel {
            Duration::from_secs(8)
        } else {
            Duration::from_millis(600)
        };
        let server = async {
            let mut stream = f.accept("/").await?;
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nx")
                .await?;
            if cancel {
                f.cancel.cancel();
            }
            let mut buffer = [0; 1];
            match stream.read(&mut buffer).await {
                Ok(0) => (),
                Err(e) if e.kind() == io::ErrorKind::ConnectionReset => (),
                _ => return Err("client did not close the stalled transfer".into()),
            }
            Test::Ok(())
        };
        let (result, served) = timeout(Duration::from_secs(4), async {
            tokio::join!(execute_web_fetch(&context, request), server)
        })
        .await?;
        served?;
        assert!(matches!(
            (cancel, result),
            (true, Err(WebToolError::Cancelled)) | (false, Err(WebToolError::TimedOut))
        ));
    }
    Ok(())
}

#[tokio::test]
async fn web_tools_permission_modes_rejection_and_expiry() -> Test {
    let f = Fixture::new().await?;
    assert!(matches!(
        execute_web_fetch(&f.context(&native(AgentMode::Ask)), f.request("/")).await?,
        WebToolOutcome::Denied { .. }
    ));
    let mut full = native(AgentMode::FullAuto);
    full.can_intercept_effects = false;
    assert!(matches!(
        execute_web_fetch(&f.context(&full), f.request("/")).await?,
        WebToolOutcome::Denied {
            reason: PermissionReason::UnsupportedAutomaticControl
        }
    ));
    let plan = native(AgentMode::Plan);
    let WebToolOutcome::AwaitingApproval {
        request,
        reason: PermissionReason::PlanApprovalRequired,
        ..
    } = execute_web_fetch(&f.context(&plan), f.request("/")).await?
    else {
        return Err("missing plan gate".into());
    };
    f.reply(&request, true)?;
    let unapproved = NativeToolContext {
        mode: AgentMode::Plan,
        ..resume(&request)
    };
    assert!(matches!(
        execute_web_fetch(&f.context(&unapproved), f.request("/")).await?,
        WebToolOutcome::Denied {
            reason: PermissionReason::PlanApprovalRequired
        }
    ));
    let auto = native(AgentMode::SandboxAuto);
    let first = pending(execute_web_fetch(&f.context(&auto), f.request("/")).await)?;
    let retry = resume(&first);
    let same = pending(execute_web_fetch(&f.context(&retry), f.request("/")).await)?;
    assert!(same.request_id == first.request_id);
    f.reply(&first, false)?;
    assert!(matches!(
        execute_web_fetch(&f.context(&retry), f.request("/")).await?,
        WebToolOutcome::Denied {
            reason: PermissionReason::ApprovalRejected
        }
    ));
    let second = pending(execute_web_fetch(&f.context(&auto), f.request("/")).await)?;
    f.reply(&second, true)?;
    let expired = NativeToolContext {
        now_ms: second.expires_at_ms,
        ..resume(&second)
    };
    assert!(matches!(
        execute_web_fetch(&f.context(&expired), f.request("/")).await,
        Err(WebToolError::ApprovalMismatch)
    ));
    f.quiet().await;
    Ok(())
}

#[tokio::test]
async fn web_tools_one_use_approval_binds_request_and_call() -> Test {
    let f = Fixture::new().await?;
    let path = "/page?number=12";
    let auto = native(AgentMode::SandboxAuto);
    let approval = pending(execute_web_fetch(&f.context(&auto), f.request(path)).await)?;
    assert_eq!(approval.operation, "web_fetch");
    assert!(approval.target == f.request("/page").url);
    assert!(!approval.arguments.join(" ").contains("number"));
    f.reply(&approval, true)?;
    let caller = resume(&approval);
    let context = f.context(&caller);
    let mut changed = f.request(path);
    changed.max_bytes -= 1;
    for request in [changed, f.request("/other"), f.request("/page?number=13")] {
        assert!(matches!(
            execute_web_fetch(&context, request).await,
            Err(WebToolError::ApprovalMismatch)
        ));
    }
    let other = NativeToolContext {
        call_id: "other",
        ..resume(&approval)
    };
    assert!(matches!(
        execute_web_fetch(&f.context(&other), f.request(path)).await,
        Err(WebToolError::ApprovalMismatch)
    ));
    f.quiet().await;
    let page = completed(
        f.exchange(
            execute_web_fetch(&context, f.request(path)),
            &[(path, ok("text/plain", "approved"))],
        )
        .await?,
    )?;
    assert_eq!(page.text, "approved");
    let stored = History::open(&f.history)?
        .permission_request(&approval.request_id)?
        .ok_or("missing request")?;
    assert_eq!(stored.state, PermissionRequestState::Consumed);
    assert!(matches!(
        execute_web_fetch(&context, f.request(path)).await?,
        WebToolOutcome::Denied {
            reason: PermissionReason::ApprovalRejected
        }
    ));
    f.quiet().await;
    Ok(())
}

#[tokio::test]
async fn web_tools_redirect_resumes_at_actual_approved_target() -> Test {
    let f = Fixture::new().await?;
    let caller = native(AgentMode::SandboxAuto);
    let first = pending(execute_web_fetch(&f.context(&caller), f.request("/start")).await)?;
    f.reply(&first, true)?;
    let next = f
        .exchange(
            execute_web_fetch(&f.context(&resume(&first)), f.request("/start")),
            &[("/start", redirect("/finish?number=5#part"))],
        )
        .await??;
    let WebToolOutcome::AwaitingApproval {
        request,
        redirect: Some(continuation),
        ..
    } = next
    else {
        return Err("redirect was not gated".into());
    };
    assert!(request.target == f.request("/finish").url);
    assert!(request.operation_fingerprint != first.operation_fingerprint);
    assert!(
        request
            .arguments
            .iter()
            .all(|arg| !arg.contains("number") && !arg.contains("part"))
    );
    let mut waiting = f.request("/start");
    waiting.redirect = Some(continuation);
    let WebToolOutcome::AwaitingApproval {
        request: again,
        redirect: Some(continuation),
        ..
    } = execute_web_fetch(&f.context(&resume(&request)), waiting).await?
    else {
        return Err("pending redirect lost its continuation".into());
    };
    assert!(again.request_id == request.request_id);
    f.quiet().await;
    f.reply(&request, true)?;
    let retry = resume(&request);
    let context = f.context(&retry);
    assert!(matches!(
        execute_web_fetch(&context, f.request("/start")).await,
        Err(WebToolError::ApprovalMismatch)
    ));
    let mut fetch = f.request("/start");
    fetch.redirect = Some(continuation);
    let page = completed(
        f.exchange(
            execute_web_fetch(&context, fetch),
            &[("/finish?number=5", ok("text/plain", "done"))],
        )
        .await?,
    )?;
    assert_eq!(page.redirects, 1);
    assert!(page.final_url == f.request("/finish").url);
    assert_eq!(page.text, "done");
    let history = History::open(&f.history)?;
    for id in [&first.request_id, &request.request_id] {
        let record = history.permission_request(id)?.ok_or("missing hop")?;
        assert_eq!(record.state, PermissionRequestState::Consumed);
        assert!(!record.target.contains(['?', '#']));
    }
    f.quiet().await;
    Ok(())
}

#[tokio::test]
async fn web_tools_competing_retries_send_only_one_request() -> Test {
    let f = Fixture::new().await?;
    let auto = native(AgentMode::SandboxAuto);
    let approval = pending(execute_web_fetch(&f.context(&auto), f.request("/")).await)?;
    f.reply(&approval, true)?;
    let caller = resume(&approval);
    let context = f.context(&caller);
    let replies = [("/", ok("text/plain", "once"))];
    let (one, two, served) = timeout(Duration::from_secs(4), async {
        tokio::join!(
            execute_web_fetch(&context, f.request("/")),
            execute_web_fetch(&context, f.request("/")),
            f.serve(&replies)
        )
    })
    .await?;
    served?;
    let mut sent = 0;
    for result in [one, two] {
        match result {
            Ok(WebToolOutcome::Completed(page)) => {
                assert_eq!(page.text, "once");
                sent += 1;
            }
            Ok(WebToolOutcome::Denied {
                reason: PermissionReason::ApprovalRejected,
            })
            | Err(WebToolError::ApprovalMismatch) => {}
            _ => return Err("unexpected result for competing approvals".into()),
        }
    }
    assert_eq!(sent, 1);
    f.quiet().await;
    Ok(())
}

#[cfg(windows)]
mod browser {
    use super::*;
    use flint_core::{
        BrowserInspectMode::{self, DomSummary, Screenshot},
        BrowserInspectRequest, BrowserInspectResult, execute_browser_inspect,
    };
    use std::process::Command;

    // A local executable checks the actual command, profile and sanitized input.
    // A descendant holds an exclusive file open until the Windows job terminates it.
    const SOURCE: &str = r##"
use std::{env, fs, io::{self, Write}, os::windows::fs::OpenOptionsExt, process::Command, thread, time::Duration};

fn main() -> io::Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    let executable = env::current_exe()?;
    let root = executable.parent().expect("fixture directory");
    if args == ["--child"] {
        let _lock = fs::OpenOptions::new().create_new(true).write(true).share_mode(0).open("lock")?;
        fs::write(root.join("live"), b"running")?;
        thread::sleep(Duration::from_secs(25));
        return Ok(());
    }
    let profile = env::current_dir()?;
    let has = |flag: &str| args.iter().any(|arg| arg == flag);
    for flag in ["--headless=new", "--disable-gpu", "--no-first-run", "--no-default-browser-check",
        "--disable-background-networking", "--disable-javascript", "--no-proxy-server",
        "--host-resolver-rules=MAP * ~NOTFOUND", "--blink-settings=imagesEnabled=false", "--incognito"] {
        assert!(has(flag));
    }
    let user_data = args.iter().find_map(|value| value.strip_prefix("--user-data-dir=")).expect("missing browser profile");
    let dir = std::path::Path::new(user_data);
    assert!(dir.is_absolute() && dir.is_dir() && dir != profile);
    assert!(dir.file_name().unwrap().to_string_lossy().starts_with("flint-web-"));
    fs::write(root.join("profile-path"), user_data)?;
    assert!(!args.iter().any(|s| s.contains("scriptEnabled=false")));
    let target = args.last().expect("missing file argument");
    assert!(target.starts_with("file:///") && target.ends_with("/snapshot.html"));
    assert!(!args.iter().any(|s| s.contains("http:") || s.contains("https:") || s.contains("number=")));
    let html = fs::read_to_string("snapshot.html")?;
    for required in ["default-src 'none'", "script-src 'none'", "frame-src 'none'", "base-uri 'none'"] {
        assert!(html.contains(required));
    }
    for forbidden in ["<script", "<style", "onerror", "<img", "<svg", "<iframe", "<link", "refresh", "src=", "href=", "hidden", "http://", "https://"] {
        assert!(!html.contains(forbidden));
    }
    if html.contains("hold-child") {
        let mut child = Command::new(&executable).arg("--child").spawn()?;
        child.wait()?;
        return Ok(());
    }
    if html.contains("overflow-errors") {
        return io::stderr().write_all(&vec![b'e'; 70 * 1024]);
    }
    if html.contains("overflow-output") {
        return io::stdout().write_all(&[b'x'; 1024]);
    }
    if html.contains("fail-process") {
        std::process::exit(2);
    }
    if has("--dump-dom") {
        print!("{}", html.replace("</body>", "<p>Rendered</p></body>"));
        return Ok(());
    }
    let png = profile.join("screen.png");
    assert!(has(&format!("--screenshot={}", png.display())));
    assert!(has("--window-size=1,1"));
    let mut image = vec![
        137,80,78,71,13,10,26,10, 0,0,0,13,73,72,68,82,0,0,0,1,0,0,0,1,8,4,0,0,0,181,28,12,2,
        0,0,0,11,73,68,65,84,120,218,99,100,248,15,0,1,5,1,1,39,24,227,102,
        0,0,0,0,73,69,78,68,174,66,96,130
    ];
    if html.contains("bad-magic") { image[0] = 0; }
    if html.contains("bad-size") { image[19] = 2; }
    fs::write(png, image)
}
"##;

    impl Fixture {
        async fn compile_browser(&self) -> Test<PathBuf> {
            let source = self.root.join("browser.rs");
            let image = self.root.join("browser.exe");
            fs::write(&source, SOURCE)?;
            let mut compiler = Command::new("rustc");
            compiler
                .arg("--edition=2024")
                .arg(source)
                .arg("-o")
                .arg(&image)
                .env("TMP", &self.root)
                .env("TEMP", &self.root);
            let output = tokio::task::spawn_blocking(move || compiler.output()).await??;
            assert!(output.status.success(), "offline fixture failed to build");
            Ok(image)
        }

        fn inspect(&self, mode: BrowserInspectMode) -> BrowserInspectRequest {
            BrowserInspectRequest::new(self.request("/page?number=42"), mode)
        }

        async fn render(
            &self,
            context: &WebToolContext<'_>,
            request: BrowserInspectRequest,
            html: &str,
        ) -> Test<Outcome<BrowserInspectResult>> {
            let result = self
                .exchange(
                    execute_browser_inspect(context, request),
                    &[("/page?number=42", ok("text/html", html))],
                )
                .await?;
            self.clean()?;
            Ok(result)
        }

        fn clean(&self) -> Test {
            let record = self.root.join("profile-path");
            if record.exists() {
                let profile = fs::read_to_string(record)?;
                assert!(
                    !Path::new(&profile).exists(),
                    "browser profile was retained"
                );
            }
            for entry in fs::read_dir(&self.history)? {
                assert!(
                    !entry?
                        .file_name()
                        .to_string_lossy()
                        .starts_with("flint-web-")
                );
            }
            Ok(())
        }
    }

    const PAGE: &str = r#"<title>One &amp; Two</title><meta http-equiv="refresh" content="0;url=http://10.0.0.1/">
        <style>@import "http://10.0.0.1/";</style><link rel="preload" href="http://10.0.0.1/">
        <script>hidden()</script><img src="http://10.0.0.1/" onerror="hidden()">
        <svg>hidden</svg><iframe src="http://10.0.0.1/">hidden</iframe>
        <p>Safe &lt;script&gt;</p><a href="http://10.0.0.1/">Link</a>
        <button>First</button> <button>Second</button><input value="hidden">"#;

    #[tokio::test]
    async fn web_tools_browser_only_renders_approved_offline_snapshot() -> Test {
        let f = Fixture::new().await?;
        let image = f.compile_browser().await?;
        let auto = native(AgentMode::SandboxAuto);
        let mut context = f.context(&auto);
        context.browser_executable = Some(&image);
        let mut blocked = f.inspect(DomSummary);
        blocked.fetch.url = "http://10.0.0.1/".to_owned();
        assert!(matches!(
            execute_browser_inspect(&context, blocked).await,
            Err(WebToolError::BlockedTarget)
        ));
        let approval = pending(execute_browser_inspect(&context, f.inspect(DomSummary)).await)?;
        assert_eq!(approval.operation, "browser_inspect");
        assert!(approval.target == f.request("/page").url);
        f.reply(&approval, true)?;
        let caller = resume(&approval);
        let mut context = f.context(&caller);
        context.browser_executable = Some(&image);
        let shot = Screenshot {
            width: 1,
            height: 1,
        };
        assert!(matches!(
            execute_browser_inspect(&context, f.inspect(shot)).await,
            Err(WebToolError::ApprovalMismatch)
        ));
        assert!(matches!(
            execute_web_fetch(&context, f.inspect(DomSummary).fetch).await,
            Err(WebToolError::ApprovalMismatch)
        ));
        let other = f.root.join("other.exe");
        fs::copy(&image, &other)?;
        context.browser_executable = Some(&other);
        assert!(matches!(
            execute_browser_inspect(&context, f.inspect(DomSummary)).await,
            Err(WebToolError::ApprovalMismatch)
        ));
        context.browser_executable = Some(&image);
        f.quiet().await;
        let dom = completed(f.render(&context, f.inspect(DomSummary), PAGE).await?)?;
        assert!(dom.page.final_url == f.request("/page").url);
        assert_eq!(dom.page.title.as_deref(), Some("One & Two"));
        assert!(dom.page.text.contains("Safe <script>"));
        assert!(dom.page.text.ends_with("Rendered"));
        assert_eq!((dom.links, dom.buttons, dom.inputs), (1, 2, 1));
        assert!(dom.png.is_none());
        assert!(matches!(
            execute_browser_inspect(&context, f.inspect(DomSummary)).await?,
            WebToolOutcome::Denied { .. }
        ));
        let full = native(AgentMode::FullAuto);
        let mut context = f.context(&full);
        context.browser_executable = Some(&image);
        let redirect_result = f
            .exchange(
                execute_browser_inspect(&context, f.inspect(DomSummary)),
                &[("/page?number=42", redirect("http://169.254.169.254/"))],
            )
            .await?;
        assert!(matches!(redirect_result, Err(WebToolError::BlockedTarget)));
        let mut bounded = f.inspect(DomSummary);
        bounded.fetch.max_bytes = 5;
        let dom = completed(f.render(&context, bounded, "firstdiscarded").await?)?;
        assert!(dom.page.truncated);
        assert!(dom.page.text.starts_with("first"));
        assert!(!dom.page.text.contains("discarded"));
        let screenshot = completed(f.render(&context, f.inspect(shot), PAGE).await?)?;
        assert_eq!(screenshot.dimensions, Some((1, 1)));
        assert!(
            screenshot
                .png
                .ok_or("missing image")?
                .starts_with(b"\x89PNG\r\n\x1a\n")
        );
        assert_eq!(screenshot.page.title.as_deref(), Some("One & Two"));
        let mut small = f.inspect(shot);
        small.max_output_bytes = 96;
        let summary = completed(f.render(&context, small, &"x".repeat(256)).await?)?;
        assert!(summary.page.truncated);
        assert_eq!(summary.page.text.len(), 96);
        for (mode, body, cap, expected) in [
            (shot, "bad-magic", 512, WebToolError::InvalidPng),
            (shot, "bad-size", 512, WebToolError::InvalidPng),
            (shot, "large", 32, WebToolError::OutputLimit),
            (
                DomSummary,
                "overflow-output",
                128,
                WebToolError::OutputLimit,
            ),
            (
                DomSummary,
                "overflow-errors",
                1024,
                WebToolError::OutputLimit,
            ),
            (
                DomSummary,
                "fail-process",
                1024,
                WebToolError::BrowserFailed,
            ),
        ] {
            let mut request = f.inspect(mode);
            request.max_output_bytes = cap;
            assert_eq!(
                f.render(&context, request, body).await?.err(),
                Some(expected)
            );
        }
        f.quiet().await;
        Ok(())
    }

    #[tokio::test]
    async fn web_tools_browser_cleanup_on_future_drop() -> Test {
        let f = Fixture::new().await?;
        let image = f.compile_browser().await?;
        let full = native(AgentMode::FullAuto);
        let mut context = f.context(&full);
        context.browser_executable = Some(&image);
        let live = f.root.join("live");
        timeout(Duration::from_secs(5), async {
            tokio::select! {
                _ = f.render(&context, f.inspect(DomSummary), "hold-child") =>
                    return Err("operation ended before being dropped".into()),
                () = async {
                    while !live.is_file() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                } => ()
            }
            loop {
                let active = fs::read_dir(&f.history)?
                    .collect::<io::Result<Vec<_>>>()?
                    .iter()
                    .any(|entry| {
                        entry
                            .file_name()
                            .to_string_lossy()
                            .starts_with("flint-web-")
                    });
                if !active {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Test::Ok(())
        })
        .await??;
        f.clean()
    }

    #[tokio::test]
    async fn web_tools_browser_kills_tree_on_timeout_and_cancel() -> Test {
        let f = Fixture::new().await?;
        let image = f.compile_browser().await?;
        let full = native(AgentMode::FullAuto);
        let mut context = f.context(&full);
        context.browser_executable = Some(&image);
        for cancel in [false, true] {
            let mut request = f.inspect(DomSummary);
            request.fetch.timeout = if cancel {
                Duration::from_secs(8)
            } else {
                Duration::from_secs(2)
            };
            let live = f.root.join("live");
            let observer = async {
                while !live.is_file() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                if cancel {
                    f.cancel.cancel();
                }
            };
            let (result, ()) = timeout(Duration::from_secs(5), async {
                tokio::join!(f.render(&context, request, "hold-child"), observer)
            })
            .await?;
            let expected = if cancel {
                WebToolError::Cancelled
            } else {
                WebToolError::TimedOut
            };
            assert_eq!(result?.err(), Some(expected));
            fs::remove_file(live)?;
            f.clean()?;
        }
        Ok(())
    }
}
