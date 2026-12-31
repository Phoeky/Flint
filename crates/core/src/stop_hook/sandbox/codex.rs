//! A private, one-turn Responses endpoint for a reviewed Codex executable.
//! The CLI never connects to the configured model directly. Only a fresh,
//! text-only completion rebuilt by Flint can reach the agent.
use super::*;
use flint_cli_host::codex;
use std::{
    net::{Ipv4Addr, TcpListener},
    sync::atomic::{AtomicBool, Ordering},
    thread,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};

const MAX_BODY: usize = 512 * 1024;
const MAX_HEADERS: usize = 16 * 1024;
fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

pub(super) struct Gate<'a> {
    pub started: tokio::sync::oneshot::Sender<()>,
    pub rejected: &'a AtomicBool,
}

pub(super) struct Route {
    listener: TcpListener,
    pub port: u16,
    pub model: String,
}

impl Route {
    pub fn bind(port: u16, model: &str) -> io::Result<Self> {
        flint_storage::CliAdapter::codex_local(port, model).map_err(|_| invalid())?;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        if listener.local_addr()?.port() == port {
            return Err(invalid());
        }
        Ok(Self {
            listener,
            port,
            model: model.to_owned(),
        })
    }

    pub fn arguments(&self) -> io::Result<Vec<String>> {
        Ok(codex::arguments(self.listener.local_addr()?.port()))
    }

    pub fn invoke(
        self,
        home: &Path,
        mut command: Command,
        input: &[u8],
        deadline: Instant,
        stop: &NativeToolCancellationToken,
        sink: super::super::display::Sink,
    ) -> io::Result<(Option<i32>, Option<String>)> {
        let mut random = [0u8; 32];
        getrandom::fill(&mut random).map_err(|_| io::Error::other("local channel unavailable"))?;
        let nonce = blake3::Hash::from(random).to_hex();
        command
            .current_dir(home)
            .env("FLINT_TURN", nonce.as_str())
            .env(
                "SystemRoot",
                std::env::var_os("SystemRoot").ok_or_else(invalid)?,
            );
        for name in [
            "CODEX_HOME",
            "HOME",
            "USERPROFILE",
            "TEMP",
            "TMP",
            "LOCALAPPDATA",
            "APPDATA",
        ] {
            command.env(name, home);
        }
        // Only fixed diagnostics. Never put the environment, request headers,
        // raw model response or stderr from the CLI into the terminal.
        command.stderr(std::process::Stdio::null());
        sink("Codex · 正在核对本轮只读请求")?;
        let failed = AtomicBool::new(false);
        thread::scope(|scope| {
            let (close, closed) = tokio::sync::oneshot::channel::<()>();
            let rejected = &failed;
            let (started, ready) = tokio::sync::oneshot::channel();
            let worker = thread::Builder::new()
                .name("flint-codex-local".into())
                .spawn_scoped(scope, move || {
                    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
                    let answer = rt.block_on(async {
                        let exchange = async {
                            ready.await.map_err(|_| invalid())?;
                            self.serve(input, nonce.as_str(), stop, rejected).await
                        };
                        tokio::select! {
                            biased;
                            _ = closed => Err(invalid()),
                            _ = tokio::time::sleep_until(deadline.into()) => Err(io::ErrorKind::TimedOut.into()),
                            answer = exchange => answer,
                        }
                    });
                    if answer.is_err() {
                        rejected.store(true, Ordering::Release);
                    }
                    answer
                })?;
            let gate = Gate { started, rejected };
            let outcome = super::cli::pump(command, input, deadline, stop, sink, Some(gate));
            drop(close);
            let expected = worker
                .join()
                .map_err(|_| io::Error::other("local channel failed"))?;
            let (code, answer) = outcome?;
            match (expected, answer) {
                (Ok(expected), Some(text)) if text == expected => Ok((code, Some(text))),
                _ => Ok((code, None)),
            }
        })
    }

    async fn serve(
        self,
        input: &[u8],
        nonce: &str,
        stop: &NativeToolCancellationToken,
        rejected: &AtomicBool,
    ) -> io::Result<String> {
        let listener = tokio::net::TcpListener::from_std(self.listener)?;
        let (mut stream, _) = listener.accept().await?;
        drop(listener);
        let request = read_request(&mut stream, nonce).await?;
        let body = codex::request(&request, input, &self.model)?;
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .http1_only()
            .build()
            .map_err(|_| invalid())?;
        if stop.is_cancelled() || rejected.load(Ordering::Acquire) {
            return Err(invalid());
        }
        let mut reply = client
            .post(format!(
                "http://127.0.0.1:{}/v1/chat/completions",
                self.port
            ))
            .json(&body)
            .send()
            .await
            .map_err(|_| invalid())?;
        if reply.status() != reqwest::StatusCode::OK
            || reply.content_length().is_some_and(|n| n > MAX_BODY as u64)
        {
            return Err(invalid());
        }
        let mut buf = Vec::new();
        while let Some(chunk) = reply.chunk().await.map_err(|_| invalid())? {
            if buf.len() + chunk.len() > MAX_BODY {
                return Err(invalid());
            }
            buf.extend_from_slice(&chunk);
        }
        let text = codex::completion(&buf)?;
        let out = codex::response(&text);
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            out.len()
        );
        if stop.is_cancelled() || rejected.load(Ordering::Acquire) {
            return Err(invalid());
        }
        stream.write_all(header.as_bytes()).await?;
        stream.write_all(out.as_bytes()).await?;
        stream.shutdown().await?;
        Ok(text)
    }
}

async fn read_request(stream: &mut TcpStream, nonce: &str) -> io::Result<Vec<u8>> {
    let mut bytes = vec![0; MAX_HEADERS];
    let mut n = 0;
    let end = loop {
        let count = stream.read(&mut bytes[n..]).await?;
        if count == 0 {
            return Err(invalid());
        }
        let start = n.saturating_sub(3);
        n += count;
        if let Some(i) = bytes[start..n].windows(4).position(|w| w == b"\r\n\r\n") {
            break start + i + 4;
        }
    };
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut req = httparse::Request::new(&mut headers);
    if !req
        .parse(&bytes[..end])
        .map_err(|_| invalid())?
        .is_complete()
        || req.method != Some("POST")
        || req.path != Some("/v1/responses")
        || req.version != Some(1)
    {
        return Err(invalid());
    }
    let mut length = None;
    let mut verified = false;
    for h in req.headers.iter() {
        match h.name.to_ascii_lowercase().as_str() {
            "x-flint-turn" if !verified && h.value == nonce.as_bytes() => verified = true,
            "content-length" if length.is_none() => {
                length = Some(
                    std::str::from_utf8(h.value)
                        .map_err(|_| invalid())?
                        .parse::<usize>()
                        .map_err(|_| invalid())?,
                );
            }
            "content-length" | "x-flint-turn" | "transfer-encoding" | "content-encoding"
            | "authorization" | "cookie" => return Err(invalid()),
            _ => {}
        }
    }
    let len = length
        .filter(|len| verified && (n - end..=MAX_BODY).contains(len))
        .ok_or_else(invalid)?;
    let mut data = vec![0; len];
    data[..n - end].copy_from_slice(&bytes[end..n]);
    stream.read_exact(&mut data[n - end..]).await?;
    Ok(data)
}
