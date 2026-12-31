//! One HTTP event stream per turn. Only the reviewed GET URL is durable.
//! The server's same-origin POST route may carry ephemeral session state.
use super::{MAX_RESPONSES, McpServer, Value, invalid, rpc_result};
use crate::{SseDecoder, SseFrame};
use reqwest::{Client, Response, StatusCode, Url, header};
use std::{
    io,
    time::{Duration, Instant},
};
use tokio::runtime::{Builder, Runtime};

const MAX_FRAME: usize = 1024 * 1024;
const EVENT_STREAM: &str = "text/event-stream";

pub struct Endpoint {
    url: Url,
    canonical: String,
}

// Check the original authority before URL parsing can normalize alternate IP
// spellings, strip empty userinfo, or infer a missing port.
fn absolute(raw: &str) -> io::Result<Url> {
    let (host, port) = raw
        .strip_prefix("http://")
        .and_then(|rest| rest.split_once('/'))
        .and_then(|(authority, _)| authority.rsplit_once(':'))
        .ok_or_else(invalid)?;
    if !matches!(host, "127.0.0.1" | "[::1]")
        || port.len() > 5
        || !port.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(invalid());
    }
    let port: u16 = port.parse().map_err(|_| invalid())?;
    let url = Url::parse(raw).map_err(|_| invalid())?;
    if port == 0 || url.host_str() != Some(host) || url.port_or_known_default() != Some(port) {
        return Err(invalid());
    }
    Ok(url)
}

impl Endpoint {
    /// Registration never contacts a peer. Pin the literal address and path,
    /// including an explicit port even when URL serialization would omit it.
    pub fn inspect(server: &McpServer) -> io::Result<Self> {
        let raw = server.endpoint.as_deref().ok_or_else(invalid)?;
        if !server.program.is_empty()
            || !server.arguments.is_empty()
            || raw.len() > 2048
            || !raw
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b":[]/._~-".contains(&b))
            || raw.split('/').any(|part| matches!(part, "." | ".."))
        {
            return Err(invalid());
        }
        let url = absolute(raw)?;
        let canonical = format!(
            "http://{}:{}{}",
            url.host_str().ok_or_else(invalid)?,
            url.port_or_known_default().ok_or_else(invalid)?,
            url.path()
        );
        Ok(Self { url, canonical })
    }

    pub fn canonical(&self) -> &str {
        &self.canonical
    }

    pub fn digest(&self) -> [u8; 32] {
        *blake3::hash(self.canonical.as_bytes()).as_bytes()
    }

    fn message_url(&self, raw: &str) -> io::Result<Url> {
        if raw.is_empty()
            || raw.len() > 4096
            || raw.starts_with("//")
            || raw.contains(['\\', '#'])
            || raw.chars().any(|c| c.is_control() || c.is_whitespace())
        {
            return Err(invalid());
        }
        let url = if raw
            .split(['/', '?'])
            .next()
            .is_some_and(|p| p.contains(':'))
        {
            absolute(raw)?
        } else {
            self.url.join(raw).map_err(|_| invalid())?
        };
        if url.origin() != self.url.origin()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(invalid());
        }
        Ok(url)
    }
}

#[cfg(test)]
#[test]
fn message_route_pins_explicit_origin_and_never_accepts_userinfo() -> io::Result<()> {
    let url = "http://127.0.0.1:80/mcp/sse";
    let endpoint = Endpoint {
        url: absolute(url)?,
        canonical: url.into(),
    };
    for route in [
        "/mcp/post?slot=1",
        "post?slot=1",
        "http://127.0.0.1:80/mcp/post?slot=1",
    ] {
        let resolved = endpoint.message_url(route)?;
        assert_eq!(resolved.path(), "/mcp/post");
        assert_eq!(resolved.query(), Some("slot=1"));
    }
    for route in [
        "",
        "//127.0.0.1:80/post",
        "http://127.0.0.1/post",
        "http://localhost:80/post",
        "http://[::1]:80/post",
        "http://127.0.0.1:81/post",
        "https://127.0.0.1:80/post",
        "http://@127.0.0.1:80/post",
        "http://127.1:80/post",
        "http://127.0.0.1:80/post#anchor",
        "/\\other",
        "/post\n",
    ] {
        assert!(endpoint.message_url(route).is_err());
    }
    assert!(endpoint.message_url(&"x".repeat(4097)).is_err());
    Ok(())
}

struct Events {
    stream: Response,
    decoder: SseDecoder,
    pending: std::vec::IntoIter<SseFrame>,
}

impl Events {
    async fn next(&mut self) -> io::Result<SseFrame> {
        loop {
            if let Some(frame) = self.pending.next() {
                // Standalone stream metadata is not an MCP message. Never use
                // it to reconnect, replay or extend the request deadline.
                if frame.event.is_none()
                    && frame.data.is_empty()
                    && (frame.retry.is_some() || frame.id.is_some())
                {
                    continue;
                }
                return Ok(frame);
            }
            let chunk = self
                .stream
                .chunk()
                .await
                .map_err(|_| invalid())?
                .ok_or(io::ErrorKind::UnexpectedEof)?;
            let frames = self.decoder.push(&chunk).map_err(|_| invalid())?;
            if frames.len() > MAX_RESPONSES {
                return Err(invalid());
            }
            self.pending = frames.into_iter();
            // A peer sending only comments must not starve cancellation.
            tokio::task::yield_now().await;
        }
    }

    async fn reply(&mut self, serial: u32) -> io::Result<Value> {
        for _ in 0..MAX_RESPONSES {
            let frame = self.next().await?;
            if !matches!(frame.event.as_deref(), None | Some("" | "message")) {
                return Err(invalid());
            }
            if let Some(result) = rpc_result(frame.data.as_bytes(), serial)? {
                return Ok(result);
            }
        }
        Err(invalid())
    }
}

struct Sender {
    http: Client,
    route: Url,
}

impl Sender {
    async fn post(&self, body: Vec<u8>) -> io::Result<()> {
        let response = self
            .http
            .post(self.route.clone())
            .header(header::CONTENT_TYPE, "application/json")
            .body(body)
            .send()
            .await
            .map_err(|_| invalid())?;
        if !response.status().is_success() {
            return Err(invalid());
        }
        Ok(())
    }
}

// The synchronous harness runs on its own worker. Drive I/O only during an
// exchange, using the same deadline and cancellation signal as the stdio peer.
fn run<T>(
    runtime: &Runtime,
    deadline: Instant,
    cancelled: &dyn Fn() -> bool,
    work: impl Future<Output = io::Result<T>>,
) -> io::Result<T> {
    runtime.block_on(async {
        tokio::pin!(work);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if cancelled() || remaining.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            tokio::select! {
                biased;
                _ = tokio::time::sleep(remaining.min(Duration::from_millis(10))) => {}
                result = &mut work => return result,
            }
        }
    })
}

pub(super) struct Peer {
    events: Events,
    sender: Sender,
    runtime: Runtime,
}

impl Peer {
    pub(super) fn open(
        endpoint: Endpoint,
        deadline: Instant,
        cancelled: &dyn Fn() -> bool,
    ) -> io::Result<Self> {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()?;
        let (events, sender) = run(&runtime, deadline, cancelled, async {
            let http = Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .http1_only()
                .build()
                .map_err(|_| invalid())?;
            let stream = http
                .get(endpoint.url.clone())
                .header(header::ACCEPT, EVENT_STREAM)
                .send()
                .await
                .map_err(|_| invalid())?;
            if stream.status() != StatusCode::OK
                || !stream
                    .headers()
                    .get(header::CONTENT_TYPE)
                    .and_then(|value| value.to_str().ok())
                    .is_some_and(|value| {
                        value
                            .split(';')
                            .next()
                            .is_some_and(|mime| mime.trim().eq_ignore_ascii_case(EVENT_STREAM))
                    })
            {
                return Err(invalid());
            }
            let mut events = Events {
                stream,
                decoder: SseDecoder::new(MAX_FRAME),
                pending: Vec::new().into_iter(),
            };
            let frame = events.next().await?;
            if frame.event.as_deref() != Some("endpoint") {
                return Err(invalid());
            }
            let route = endpoint.message_url(&frame.data)?;
            Ok((events, Sender { http, route }))
        })?;
        Ok(Self {
            events,
            sender,
            runtime,
        })
    }

    pub(super) fn notify(
        &self,
        notification: &[u8],
        deadline: Instant,
        cancelled: &dyn Fn() -> bool,
    ) -> io::Result<()> {
        run(
            &self.runtime,
            deadline,
            cancelled,
            self.sender.post(notification.to_vec()),
        )
    }

    pub(super) fn exchange(
        &mut self,
        request: Vec<u8>,
        serial: u32,
        deadline: Instant,
        cancelled: &dyn Fn() -> bool,
    ) -> io::Result<Value> {
        if request.len() > 65536 {
            return Err(invalid());
        }
        run(&self.runtime, deadline, cancelled, async {
            // Drain notifications and the entire reply even when the peer
            // acknowledges POST only after flushing the SSE stream.
            let ((), message) =
                tokio::try_join!(self.sender.post(request), self.events.reply(serial))?;
            Ok(message)
        })
    }
}
