use flint_core::{
    ApiKey, ByokClient, CancellationToken, ChatMessage, ChatRequest, MessageRole, ProviderFormat,
};
use flint_daemon::byok::{AskRequest, ByokAskRunner};
use flint_protocol::{Confidence, ModelRole, Payload, TaskState};
use flint_storage::{AskState, History, UsageScope};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    thread,
    time::Duration,
};

type Test = Result<(), Box<dyn std::error::Error>>;

fn credential() -> String {
    concat!("fixture", "-val", "-01").to_owned()
}

fn request(store: &std::path::Path, endpoint: String, request_id: &str) -> AskRequest {
    AskRequest {
        store: store.to_owned(),
        session_id: "session".into(),
        task_id: "task".into(),
        turn_no: 1,
        user_text: "你好".into(),
        chat: ChatRequest {
            format: ProviderFormat::OpenAiCompatible,
            endpoint,
            api_key: ApiKey::new(credential()),
            request_id: request_id.into(),
            provider: "fixture".into(),
            model: "model".into(),
            role: ModelRole::Planner,
            system: None,
            messages: vec![ChatMessage::new(MessageRole::User, "你好")],
            reasoning_effort: None,
            max_tokens: 32,
        },
        timeout: Duration::from_secs(3),
    }
}

fn server(body: Vec<u8>) -> (String, thread::JoinHandle<()>) {
    server_after(body, Duration::ZERO)
}

fn server_after(body: Vec<u8>, delay: Duration) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind loopback");
    let address = listener.local_addr().expect("local address");
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept request");
        read_request(&mut stream);
        thread::sleep(delay);
        stream.write_all(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .as_bytes(),
        ).expect("write response headers");
        let _ = stream.write_all(&body);
    });
    (format!("http://{address}/stream"), handle)
}

fn read_request(stream: &mut TcpStream) -> Vec<u8> {
    let mut reader = BufReader::new(stream.try_clone().expect("clone request"));
    let mut headers = Vec::new();
    loop {
        let mut line = Vec::new();
        reader.read_until(b'\n', &mut line).expect("read header");
        assert!(!line.is_empty(), "unexpected EOF before request body");
        let end = line == b"\r\n";
        headers.extend_from_slice(&line);
        if end {
            break;
        }
    }
    let header_text = String::from_utf8(headers).expect("request headers");
    let length = header_text
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().expect("length"))
        })
        .unwrap_or(0);
    let mut body = vec![0; length];
    reader.read_exact(&mut body).expect("read body");
    body
}

fn full_body() -> Vec<u8> {
    [
        "data: {\"choices\":[{\"delta\":{\"content\":\"你好\"}}]}\n\n",
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":4}}\n\n",
        "data: [DONE]\n\n",
    ]
    .concat()
    .into_bytes()
}

#[test]
fn complete_ask_stream_persists_cumulative_usage_and_answer_once() -> Test {
    let (endpoint, server) = server(full_body());
    let store = tempfile::tempdir()?;
    let request = request(store.path(), endpoint, "request");
    let mut events = Vec::new();
    let report =
        ByokAskRunner::new(ByokClient::new()?).run(request, CancellationToken::new(), |event| {
            events.push(event);
            Ok(())
        })?;
    server.join().expect("server thread");
    assert_eq!(report.state, AskState::Answered);
    assert_eq!(report.answer.as_deref(), Some("你好"));
    assert_eq!(report.usage_updates, 1);
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Payload::TextDelta { text } if text == "你好"))
    );
    assert!(events.iter().any(|event| matches!(
        event,
        Payload::TaskStateChanged {
            state: TaskState::Completed
        }
    )));
    let history = History::read_only(store.path())?;
    let turn = history.page("session", None, 1)?.remove(0);
    assert_eq!(turn.ask_state, Some(AskState::Answered));
    assert_eq!(turn.assistant_text, "你好");
    let usage = history.usage_page(UsageScope::Session("session"), None, 5)?;
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0].usage.input_tokens, Some(12));
    assert_eq!(usage[0].usage.output_tokens, Some(4));
    assert_eq!(usage[0].usage.confidence, Confidence::Reported);
    Ok(())
}

#[test]
fn truncated_stream_fails_without_publishing_partial_answer() -> Test {
    let (endpoint, server) = server(
        "data: {\"choices\":[{\"delta\":{\"content\":\"半截\"},\"finish_reason\":\"stop\"}]}\n\n"
            .as_bytes()
            .to_vec(),
    );
    let store = tempfile::tempdir()?;
    let request = request(store.path(), endpoint, "request");
    let result =
        ByokAskRunner::new(ByokClient::new()?).run(request, CancellationToken::new(), |_| Ok(()));
    server.join().expect("server thread");
    assert!(result.is_err());
    let history = History::read_only(store.path())?;
    let turn = history.page("session", None, 1)?.remove(0);
    assert_eq!(turn.ask_state, Some(AskState::Failed));
    assert!(turn.assistant_text.is_empty());
    Ok(())
}

#[test]
fn connection_and_stream_share_one_deadline() -> Test {
    let (endpoint, server) = server_after(full_body(), Duration::from_millis(200));
    let store = tempfile::tempdir()?;
    let mut request = request(store.path(), endpoint, "request");
    request.timeout = Duration::from_millis(30);
    let result =
        ByokAskRunner::new(ByokClient::new()?).run(request, CancellationToken::new(), |_| Ok(()));
    server.join().expect("server thread");
    let report = result?;
    assert_eq!(report.state, AskState::TimedOut);
    let history = History::read_only(store.path())?;
    let turn = history.page("session", None, 1)?.remove(0);
    assert_eq!(turn.ask_state, Some(AskState::TimedOut));
    assert!(turn.assistant_text.is_empty());
    Ok(())
}

#[test]
fn cancelling_before_response_headers_is_not_a_transport_failure() -> Test {
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let endpoint = format!("http://{}/stream", listener.local_addr()?);
    let cancellation = CancellationToken::new();
    let stop = cancellation.clone();
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().expect("accept request");
        read_request(&mut socket);
        stop.cancel();
        let mut byte = [0];
        socket
            .set_read_timeout(Some(Duration::from_secs(4)))
            .expect("read timeout");
        match socket.read(&mut byte) {
            Ok(0) => (),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
                ) => {}
            _ => panic!("cancelled client did not close the connection"),
        }
    });
    let dir = tempfile::tempdir()?;
    let request = request(dir.path(), endpoint, "cancel-opening");
    let mut states = Vec::new();
    let result = ByokAskRunner::new(ByokClient::new()?).run(request, cancellation, |event| {
        if let Payload::TaskStateChanged { state } = event {
            states.push(state);
        }
        Ok(())
    });
    server.join().expect("server thread");
    let history = History::read_only(dir.path())?;
    assert_eq!(
        history.page("session", None, 1)?[0].ask_state,
        Some(AskState::Cancelled)
    );
    assert_eq!(states, [TaskState::Running, TaskState::Cancelled]);
    assert_eq!(result?.state, AskState::Cancelled);
    Ok(())
}

#[test]
fn untrusted_provider_diagnostics_never_reach_the_event_sink() -> Test {
    let (endpoint, server) = server(
        b"data: {\"error\":{\"type\":\"raw-kind\",\"message\":\"raw-diagnostic\"}}\n\n".to_vec(),
    );
    let dir = tempfile::tempdir()?;
    let request = request(dir.path(), endpoint, "error");
    let mut events = Vec::new();
    let result =
        ByokAskRunner::new(ByokClient::new()?).run(request, CancellationToken::new(), |event| {
            events.push(event);
            Ok(())
        });
    server.join().expect("server thread");
    assert_eq!(result?.state, AskState::Failed);
    assert!(
        matches!(events.as_slice(), [Payload::TaskStateChanged { state: TaskState::Running },
        Payload::Error { code, message, .. }, Payload::TaskStateChanged { state: TaskState::Failed }]
        if !code.contains("raw-kind") && !message.contains("raw-diagnostic"))
    );
    Ok(())
}

#[path = "byok/desktop.rs"]
mod desktop;
#[path = "byok/host.rs"]
mod host;
