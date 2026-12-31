//! Approved HTTP reads and offline inspection. Only the HTTP client sees remote URLs.
//!
//! Run on a driven Tokio runtime with I/O and time enabled. A current-thread
//! runtime with one blocking thread suffices. Await these operations directly
//! so the blocking pool is available for approvals, DNS and browser work.
use crate::{
    CancellationToken, NativeToolCancellationToken, NativeToolContext, OperationClass,
    PermissionAction, PermissionContext, PermissionOperation, PermissionReason,
    evaluate_permission,
};
use flint_protocol::AgentMode;
use flint_storage::{History, PermissionRequestRecord, PermissionRequestState};
use reqwest::{Client, Url, dns, header, redirect};
use std::{
    fs,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{Semaphore, SemaphorePermit};

const MAX_BYTES: usize = 1024 * 1024;
const MAX_HOPS: u8 = 5;
const MAX_URL: usize = 4096;
const MAX_ADDRESSES: usize = 64;
const POLL: Duration = Duration::from_millis(10);
const APPROVAL_TTL_MS: u64 = 300_000;
static NONCE: AtomicU64 = AtomicU64::new(0);
static WORKERS: Semaphore = Semaphore::const_new(4);

/// Host-owned settings. Never populate the executable override from model arguments.
pub struct WebToolContext<'a> {
    pub native: &'a NativeToolContext<'a>,
    pub workspace_root: &'a Path,
    pub history_root: &'a Path,
    pub cancellation: &'a CancellationToken,
    pub browser_executable: Option<&'a Path>,
}

/// A bounded GET. Only literal loopback addresses and localhost names can opt in.
/// The original URL, including the query, participates in approval identity.
pub struct WebFetchRequest {
    pub url: String,
    pub allow_loopback: bool,
    pub max_bytes: usize,
    pub timeout: Duration,
    /// Supply the opaque continuation with its new approval ID to resume a redirect.
    pub redirect: Option<WebRedirect>,
}

impl WebFetchRequest {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            allow_loopback: false,
            max_bytes: 256 * 1024,
            timeout: Duration::from_secs(15),
            redirect: None,
        }
    }
}

/// Only the host can retain this. The destination can contain private query values.
pub struct WebRedirect {
    url: Url,
    hops: u8,
    chain: [u8; 32],
}

pub struct WebFetchResult {
    pub final_url: String,
    pub status: u16,
    pub content_type: &'static str,
    pub redirects: u8,
    pub bytes_read: usize,
    pub truncated: bool,
    pub title: Option<String>,
    pub text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BrowserInspectMode {
    DomSummary,
    Screenshot { width: u32, height: u32 },
}

pub struct BrowserInspectRequest {
    pub fetch: WebFetchRequest,
    pub mode: BrowserInspectMode,
    pub max_output_bytes: usize,
}

impl BrowserInspectRequest {
    pub fn new(fetch: WebFetchRequest, mode: BrowserInspectMode) -> Self {
        Self {
            fetch,
            mode,
            max_output_bytes: MAX_BYTES,
        }
    }
}

pub struct BrowserInspectResult {
    pub page: WebFetchResult,
    pub links: usize,
    pub buttons: usize,
    pub inputs: usize,
    pub png: Option<Vec<u8>>,
    pub dimensions: Option<(u32, u32)>,
}

/// Pending requests are persisted in the native approval store. Only the host
/// may resolve them. Keep the continuation in memory and pass it back unchanged.
pub enum WebToolOutcome<T> {
    Completed(T),
    AwaitingApproval {
        request: Box<PermissionRequestRecord>,
        reason: PermissionReason,
        redirect: Option<WebRedirect>,
    },
    Denied {
        reason: PermissionReason,
    },
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum WebToolError {
    #[error("invalid HTTP target")]
    InvalidUrl,
    #[error("network target blocked")]
    BlockedTarget,
    #[error("redirect limit exceeded")]
    RedirectLimit,
    #[error("invalid size or viewport")]
    InvalidLimit,
    #[error("web operation cancelled")]
    Cancelled,
    #[error("web operation timed out")]
    TimedOut,
    #[error("HTTP transport failed")]
    Transport,
    #[error("approval does not match this operation or has expired")]
    ApprovalMismatch,
    #[error("approval storage failed")]
    Storage,
    #[error("worker failed")]
    Worker,
    #[error("no supported browser available")]
    BrowserUnavailable,
    #[error("offline browser failed")]
    BrowserFailed,
    #[error("browser output exceeded the byte limit")]
    OutputLimit,
    #[error("invalid browser screenshot")]
    InvalidPng,
    #[error("could not remove the isolated browser profile")]
    Cleanup,
}

type Result<T> = std::result::Result<T, WebToolError>;

struct Budget {
    started: Instant,
    deadline: Instant,
    cancellation: CancellationToken,
    native: NativeToolCancellationToken,
    dropped: NativeToolCancellationToken,
}

impl Budget {
    fn check(&self) -> Result<()> {
        if self.cancellation.is_cancelled()
            || self.native.is_cancelled()
            || self.dropped.is_cancelled()
        {
            return Err(WebToolError::Cancelled);
        }
        if Instant::now() >= self.deadline {
            return Err(WebToolError::TimedOut);
        }
        Ok(())
    }

    async fn bounded<T>(&self, work: impl Future<Output = Result<T>>) -> Result<T> {
        tokio::pin!(work);
        loop {
            self.check()?;
            let remaining = self.deadline.saturating_duration_since(Instant::now());
            tokio::select! {
                result = &mut work => {
                    self.check()?;
                    return result;
                }
                _ = tokio::time::sleep(POLL.min(remaining)) => {}
            }
        }
    }
}

fn literal(host: &str) -> Option<IpAddr> {
    host.trim_start_matches('[')
        .trim_end_matches(']')
        .parse()
        .ok()
}

fn check_ip(ip: IpAddr, allow_loopback: bool) -> Result<()> {
    let ip = ip.to_canonical();
    let allowed = if ip.is_loopback() {
        allow_loopback
    } else {
        match ip {
            IpAddr::V4(addr) => {
                let [a, b, c, d] = addr.octets();
                a != 0
                    && a < 224
                    && (a, b, c, d) != (168, 63, 129, 16)
                    && !addr.is_private()
                    && !addr.is_link_local()
                    && !addr.is_documentation()
                    && !matches!(
                        (a, b, c),
                        (100, 64..=127, _) | (192, 0, 0) | (192, 88, 99) | (198, 18..=19, _)
                    )
            }
            IpAddr::V6(addr) => {
                // Only global unicast. Exclude transition, special-use and documentation prefixes.
                let [first, second, ..] = addr.segments();
                (0x2000..0x4000).contains(&first)
                    && !matches!(
                        (first, second),
                        (0x2001, 0..=0x1ff | 0xdb8) | (0x2002, _) | (0x3fff, _)
                    )
            }
        }
    };
    if allowed {
        Ok(())
    } else {
        Err(WebToolError::BlockedTarget)
    }
}

fn localhost(host: &str) -> bool {
    let name = host.strip_suffix('.').unwrap_or(host);
    name == "localhost" || name.ends_with(".localhost")
}

fn validate_url(raw: &str, base: Option<&Url>, allow_loopback: bool) -> Result<Url> {
    let invalid = WebToolError::InvalidUrl;
    if raw.is_empty()
        || raw.len() > MAX_URL
        || raw.contains(['\\', '\r', '\n', '\t'])
        || raw.trim() != raw
        || raw.chars().any(char::is_control)
    {
        return Err(invalid);
    }
    // URL parsing normalizes empty user information and missing slashes. Reject both first.
    let authority = if let Some(rest) = raw.strip_prefix("//") {
        Some(rest)
    } else if let Some((scheme, rest)) = raw.split_once(':')
        && !scheme.contains(['/', '?', '#'])
    {
        if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
            return Err(invalid);
        }
        Some(rest.strip_prefix("//").ok_or(WebToolError::InvalidUrl)?)
    } else {
        None
    };
    if let Some(rest) = authority {
        let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
        if host.is_empty() || host.contains('@') || host.ends_with(':') {
            return Err(invalid);
        }
    }
    let mut url = Url::options()
        .base_url(base)
        .parse(raw)
        .map_err(|_| WebToolError::InvalidUrl)?;
    url.set_fragment(None);
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port() == Some(0)
        || url.as_str().len() > MAX_URL
    {
        return Err(invalid);
    }
    let host = url.host_str().ok_or(WebToolError::InvalidUrl)?;
    if let Some(ip) = literal(host) {
        check_ip(ip, allow_loopback)?;
    } else {
        let domain = host.strip_suffix('.').unwrap_or(host);
        if domain.len() > 253
            || domain.split('.').any(|part| {
                part.is_empty()
                    || part.len() > 63
                    || part.starts_with('-')
                    || part.ends_with('-')
                    || !part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
        {
            return Err(invalid);
        }
        if localhost(host) && !allow_loopback {
            return Err(WebToolError::BlockedTarget);
        }
    }
    Ok(url)
}

fn display_url(url: &Url) -> String {
    // Never persist a query, even when its parameter names are unfamiliar.
    let mut safe = url.clone();
    safe.set_query(None);
    safe.set_fragment(None);
    safe.into()
}

// No fallback to the system DNS resolver if the transport ever asks for
// a different name than the explicit per-hop override below.
struct NoFallback;

impl dns::Resolve for NoFallback {
    fn resolve(&self, _: dns::Name) -> dns::Resolving {
        Box::pin(async { Err(std::io::Error::other("unpinned HTTP target").into()) })
    }
}

fn check_answers(host: &str, addresses: &[SocketAddr], allow_loopback: bool) -> Result<()> {
    if addresses.is_empty() || addresses.len() > MAX_ADDRESSES {
        return Err(WebToolError::BlockedTarget);
    }
    // Local names cannot escape to public IPs. Likewise, opting in to local
    // development never permits a public name to switch to a loopback address.
    let local = localhost(host) || literal(host).is_some_and(|ip| ip.to_canonical().is_loopback());
    for addr in addresses {
        let ip = addr.ip().to_canonical();
        if ip.is_loopback() != local {
            return Err(WebToolError::BlockedTarget);
        }
        check_ip(ip, allow_loopback)?;
    }
    Ok(())
}

async fn get(url: &Url, gate: &Gate) -> Result<reqwest::Response> {
    let host = url.host_str().ok_or(WebToolError::InvalidUrl)?;
    let port = url
        .port_or_known_default()
        .ok_or(WebToolError::InvalidUrl)?;
    let addresses = if let Some(ip) = literal(host) {
        vec![SocketAddr::new(ip, port)]
    } else {
        // Never send arbitrary localhost subdomains to the OS resolver.
        let lookup = if localhost(host) { "localhost" } else { host };
        tokio::net::lookup_host((lookup, port))
            .await
            .map_err(|_| WebToolError::Transport)?
            .take(MAX_ADDRESSES + 1)
            .collect()
    };
    check_answers(host, &addresses, gate.request.allow_loopback)?;
    // A fresh client per hop avoids connection reuse and pins the original HTTP/TLS name
    // to exactly the checked answers. No proxy, automatic redirects or request replay.
    let host = host.to_owned();
    let (client, addresses) = on_worker(&gate.budget, move || {
        let client = Client::builder()
            .no_proxy()
            .redirect(redirect::Policy::none())
            .retry(reqwest::retry::never())
            .referer(false)
            .dns_resolver(Arc::new(NoFallback))
            .resolve_to_addrs(&host, &addresses)
            .build()
            .map_err(|_| WebToolError::Transport)?;
        Ok((client, addresses))
    })
    .await?;
    gate.budget.check()?;
    let response = client
        .get(url.clone())
        .send()
        .await
        .map_err(|_| WebToolError::Transport)?;
    if !response
        .remote_addr()
        .is_some_and(|peer| addresses.contains(&peer))
    {
        return Err(WebToolError::BlockedTarget);
    }
    Ok(response)
}

// Never block a pool thread waiting for network work. Tokio's resolver
// may itself need the only available blocking thread.
async fn on_worker<T: Send + 'static>(
    budget: &Budget,
    job: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    budget.check()?;
    let (started, mut queued) = tokio::sync::oneshot::channel();
    let task = tokio::task::spawn_blocking(move || {
        started.send(()).map_err(|_| WebToolError::Cancelled)?;
        job()
    });

    // A saturated pool may not poll the job before the deadline. Close the
    // channel to prevent a late start. If the worker already signalled, wait
    // for its cooperative cancellation and browser profile cleanup instead.
    loop {
        if let Err(error) = budget.check() {
            queued.close();
            if queued.try_recv().is_err() {
                task.abort();
                return Err(error);
            }
            break;
        }
        tokio::select! {
            signal = &mut queued => {
                signal.map_err(|_| WebToolError::Worker)?;
                break;
            }
            _ = tokio::time::sleep(POLL) => {}
        }
    }
    task.await.map_err(|_| WebToolError::Worker)?
}

/// Dropping the caller also cancels a running browser job.
struct StopOnDrop(NativeToolCancellationToken);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

struct Call {
    workspace: PathBuf,
    history: PathBuf,
    session: String,
    task: String,
    turn: String,
    call: String,
    mode: AgentMode,
    plan_approved: bool,
    scope: Vec<PathBuf>,
    intercept: bool,
    approval: Option<String>,
    now_ms: u64,
}

impl From<&WebToolContext<'_>> for Call {
    fn from(context: &WebToolContext<'_>) -> Self {
        let native = context.native;
        Self {
            workspace: context.workspace_root.to_owned(),
            history: context.history_root.to_owned(),
            session: native.session_id.to_owned(),
            task: native.task_id.to_owned(),
            turn: native.turn_id.to_owned(),
            call: native.call_id.to_owned(),
            mode: native.mode,
            plan_approved: native.plan_approved,
            scope: native.approved_plan_scope.to_owned(),
            intercept: native.can_intercept_effects,
            approval: native.approval_request_id.map(str::to_owned),
            now_ms: native.now_ms,
        }
    }
}

struct Browser {
    executable: PathBuf,
    mode: BrowserInspectMode,
    output_cap: usize,
    #[cfg(windows)]
    image: fs::File,
}

struct Target {
    url: Url,
    hops: u8,
    chain: [u8; 32],
}

impl Target {
    fn initial(request: &mut WebFetchRequest) -> Result<Self> {
        let url = validate_url(&request.url, None, request.allow_loopback)?;
        if let Some(redirect) = request.redirect.take() {
            validate_url(redirect.url.as_str(), None, request.allow_loopback)?;
            return Ok(Self {
                url: redirect.url,
                hops: redirect.hops,
                chain: redirect.chain,
            });
        }
        Ok(Self {
            url,
            hops: 0,
            chain: [0; 32],
        })
    }

    fn follow(&mut self, location: &str, allow_loopback: bool) -> Result<()> {
        if self.hops >= MAX_HOPS {
            return Err(WebToolError::RedirectLimit);
        }
        let next = validate_url(location, Some(&self.url), allow_loopback)?;
        let mut chain = blake3::Hasher::new();
        chain.update(&self.chain);
        chain.update(self.url.as_str().as_bytes());
        self.chain = *chain.finalize().as_bytes();
        self.url = next;
        self.hops += 1;
        Ok(())
    }
}

struct Gate {
    caller: Call,
    request: WebFetchRequest,
    browser: Option<Browser>,
    budget: Arc<Budget>,
    // Hold the slot through worker cleanup even if the caller drops the future.
    _permit: SemaphorePermit<'static>,
}

impl Gate {
    fn name(&self) -> &'static str {
        if self.browser.is_some() {
            "browser_inspect"
        } else {
            "web_fetch"
        }
    }

    fn arguments(&self, target: &Target) -> Vec<String> {
        let mut args = vec![
            "GET".to_owned(),
            format!("redirect={}", target.hops),
            format!("loopback={}", self.request.allow_loopback),
            format!("max_bytes={}", self.request.max_bytes),
            format!("timeout={:?}", self.request.timeout),
        ];
        if target.url.query().is_some() {
            args.push("query=[redacted]".to_owned());
        }
        if let Some(browser) = &self.browser {
            args.push(format!("offline={:?}", browser.mode));
            args.push(format!("max_output_bytes={}", browser.output_cap));
            args.push(format!("browser={}", browser.executable.display()));
        }
        args
    }

    fn operation(&self, target: &Target, arguments: &[String]) -> PermissionOperation {
        let caller = &self.caller;
        let mut hash = blake3::Hasher::new_derive_key("Flint web operation v1");
        let mut bind = |bytes: &[u8]| {
            hash.update(&(bytes.len() as u64).to_le_bytes());
            hash.update(bytes);
        };
        for value in [
            self.name(),
            &caller.session,
            &caller.task,
            &caller.turn,
            &caller.call,
            &self.request.url,
            target.url.as_str(),
        ] {
            bind(value.as_bytes());
        }
        bind(&target.chain);
        bind(&[
            caller.mode as u8,
            caller.plan_approved as u8,
            caller.intercept as u8,
        ]);
        bind(caller.workspace.as_os_str().as_encoded_bytes());
        bind(&caller.scope.len().to_le_bytes());
        for path in &caller.scope {
            bind(path.as_os_str().as_encoded_bytes());
        }
        for value in arguments {
            bind(value.as_bytes());
        }
        // HTTP targets are immutable identity material, never interpreted as local paths.
        let paths = self
            .browser
            .as_ref()
            .map(|browser| vec![browser.executable.clone()])
            .unwrap_or_default();
        PermissionOperation::new(
            OperationClass::HighRisk,
            paths,
            false,
            hash.finalize().as_bytes().to_vec(),
        )
    }

    fn now_ms(&self) -> u64 {
        self.caller
            .now_ms
            .saturating_add(self.budget.started.elapsed().as_millis() as u64)
    }

    fn authorize<T>(&self, target: &Target, id: Option<&str>) -> Result<Option<WebToolOutcome<T>>> {
        let caller = &self.caller;
        let args = self.arguments(target);
        let operation = self.operation(target, &args);
        let mut policy = PermissionContext {
            mode: caller.mode,
            workspace_root: &caller.workspace,
            plan_approved: caller.plan_approved,
            approved_plan_scope: &caller.scope,
            can_intercept_effects: caller.intercept,
            approved_operation_fingerprint: None,
            snapshot_fingerprint: None,
        };
        let decision = evaluate_permission(&policy, &operation);
        let reason = decision.reason;
        match decision.action {
            PermissionAction::Allow if id.is_none() => return Ok(None),
            PermissionAction::Allow => return Err(WebToolError::ApprovalMismatch),
            PermissionAction::Deny | PermissionAction::RequireSnapshot => {
                return Ok(Some(WebToolOutcome::Denied { reason }));
            }
            PermissionAction::RequireApproval => {}
        }
        let fingerprint = decision
            .operation_fingerprint
            .ok_or(WebToolError::ApprovalMismatch)?;
        self.budget.check()?;
        let mut history = History::open(&caller.history).map_err(|_| WebToolError::Storage)?;
        let now = self.now_ms();
        let shown = display_url(&target.url);
        let record = if let Some(id) = id {
            let stored = history
                .permission_request(id)
                .map_err(|_| WebToolError::Storage)?
                .ok_or(WebToolError::ApprovalMismatch)?;
            if stored.session_id != caller.session
                || stored.task_id != caller.task
                || stored.turn_id != caller.turn
                || stored.operation != self.name()
                || stored.operation_fingerprint != fingerprint
                || stored.target != shown
                || stored.arguments != args
                || now < stored.created_at_ms
                || now >= stored.expires_at_ms
            {
                return Err(WebToolError::ApprovalMismatch);
            }
            stored
        } else {
            let mut nonce = blake3::Hasher::new();
            nonce.update(&fingerprint);
            nonce.update(&now.to_le_bytes());
            nonce.update(&NONCE.fetch_add(1, Ordering::Relaxed).to_le_bytes());
            let request = PermissionRequestRecord {
                request_id: format!("approval-{}", nonce.finalize().to_hex()),
                session_id: caller.session.clone(),
                task_id: caller.task.clone(),
                turn_id: caller.turn.clone(),
                operation_fingerprint: fingerprint,
                operation: self.name().to_owned(),
                target: shown,
                arguments: args,
                impact: if self.browser.is_some() {
                    "Send one HTTP GET and render an isolated offline snapshot"
                } else {
                    "Send one HTTP GET"
                }
                .to_owned(),
                risk: if reason == PermissionReason::PlanApprovalRequired {
                    "Unapproved task plan"
                } else {
                    "The destination receives the requested path and query"
                }
                .to_owned(),
                created_at_ms: now,
                expires_at_ms: now.saturating_add(APPROVAL_TTL_MS),
                state: PermissionRequestState::Pending,
                resolved_at_ms: None,
                consumed_at_ms: None,
            };
            self.budget.check()?;
            let registered = history
                .register_permission_request(&request)
                .map_err(|_| WebToolError::Storage)?;
            // A fresh call must never inherit a previous reply, even after a restart.
            if registered.state != PermissionRequestState::Pending {
                return Err(WebToolError::ApprovalMismatch);
            }
            registered
        };
        self.budget.check()?;
        if self.now_ms() >= record.expires_at_ms {
            return Err(WebToolError::ApprovalMismatch);
        }
        match record.state {
            PermissionRequestState::Denied | PermissionRequestState::Consumed => {
                return Ok(Some(WebToolOutcome::Denied {
                    reason: PermissionReason::ApprovalRejected,
                }));
            }
            PermissionRequestState::Pending => {}
            PermissionRequestState::Approved => {
                policy.approved_operation_fingerprint = Some(fingerprint);
                let verified = evaluate_permission(&policy, &operation);
                if verified.action != PermissionAction::Allow
                    || verified.operation_fingerprint != Some(fingerprint)
                {
                    return Ok(Some(WebToolOutcome::Denied {
                        reason: verified.reason,
                    }));
                }
                self.budget.check()?;
                if !history
                    .consume_permission_request(
                        &record.request_id,
                        &caller.session,
                        &caller.task,
                        fingerprint,
                        self.now_ms(),
                    )
                    .map_err(|_| WebToolError::Storage)?
                {
                    return Err(WebToolError::ApprovalMismatch);
                }
                return Ok(None);
            }
        }
        let redirect = (target.hops != 0).then(|| WebRedirect {
            url: target.url.clone(),
            hops: target.hops,
            chain: target.chain,
        });
        Ok(Some(WebToolOutcome::AwaitingApproval {
            request: Box::new(record),
            reason,
            redirect,
        }))
    }
}

struct Download {
    status: u16,
    mime: &'static str,
    body: Vec<u8>,
    truncated: bool,
}

enum Response {
    Redirect(String),
    Page(Download),
}

async fn download(url: &Url, gate: &Gate) -> Result<Response> {
    let mut response = get(url, gate).await?;
    let status = response.status().as_u16();
    if matches!(status, 301 | 302 | 303 | 307 | 308) {
        let location = response
            .headers()
            .get(header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .ok_or(WebToolError::InvalidUrl)?;
        return Ok(Response::Redirect(location.to_owned()));
    }
    // Return only a normalized media type. No arbitrary header value crosses this boundary.
    let mime = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let mut body = Vec::new();
    let mut truncated = false;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| WebToolError::Transport)?
    {
        let room = gate.request.max_bytes - body.len();
        body.extend_from_slice(&chunk[..room.min(chunk.len())]);
        if chunk.len() > room {
            truncated = true;
            break;
        }
    }
    let mime = match mime.as_str() {
        "text/html" | "application/xhtml+xml" => "text/html",
        "application/json" => "application/json",
        "" if body.iter().find(|byte| !byte.is_ascii_whitespace()) == Some(&b'<') => "text/html",
        _ => "text/plain",
    };
    Ok(Response::Page(Download {
        status,
        mime,
        body,
        truncated,
    }))
}

fn bounded_string(mut text: String, cap: usize, truncated: &mut bool) -> String {
    if text.len() > cap {
        text.truncate(text.floor_char_boundary(cap));
        *truncated = true;
    }
    text
}

impl Download {
    fn parse(self, target: &Target, cap: usize, for_browser: bool) -> (WebFetchResult, Document) {
        let raw = String::from_utf8_lossy(&self.body);
        let mut doc = if self.mime == "text/html" {
            Document::parse(&raw, for_browser)
        } else {
            let mut doc = Document::default();
            if for_browser {
                doc.snapshot.push_str("<pre>");
                escape(&mut doc.snapshot, &raw);
                doc.snapshot.push_str("</pre>");
            }
            doc.text = raw.into_owned();
            doc
        };
        let mut truncated = self.truncated;
        let title = doc
            .title
            .take()
            .map(|s| bounded_string(s, cap, &mut truncated));
        let text = bounded_string(std::mem::take(&mut doc.text), cap, &mut truncated);
        let page = WebFetchResult {
            final_url: display_url(&target.url),
            status: self.status,
            content_type: self.mime,
            redirects: target.hops,
            bytes_read: self.body.len(),
            truncated,
            title,
            text,
        };
        (page, doc)
    }
}

fn decode(text: &str, mut emit: impl FnMut(char)) {
    let mut rest = text;
    while let Some(ch) = rest.chars().next() {
        rest = &rest[ch.len_utf8()..];
        if ch == '&'
            && let Some(end) = rest.bytes().take(12).position(|b| b == b';')
        {
            let entity = match &rest[..end] {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some(' '),
                value if value.starts_with("#x") || value.starts_with("#X") => {
                    u32::from_str_radix(&value[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                }
                value => value
                    .strip_prefix('#')
                    .and_then(|v| v.parse().ok())
                    .and_then(char::from_u32),
            };
            if let Some(decoded) = entity {
                emit(decoded);
                rest = &rest[end + 1..];
                continue;
            }
        }
        emit(ch);
    }
}

fn escape(output: &mut String, text: &str) {
    for ch in text.chars() {
        match ch {
            '<' => output.push_str("&lt;"),
            '>' => output.push_str("&gt;"),
            '&' => output.push_str("&amp;"),
            _ => output.push(ch),
        }
    }
}

#[derive(Default)]
struct Document {
    title: Option<String>,
    text: String,
    snapshot: String,
    links: usize,
    buttons: usize,
    inputs: usize,
}

fn tag_end(input: &str) -> Option<usize> {
    let mut quote = None;
    for (i, ch) in input.char_indices() {
        match quote {
            Some(q) if ch == q => quote = None,
            None if matches!(ch, '\'' | '"') => quote = Some(ch),
            None if ch == '>' => return Some(i),
            _ => {}
        }
    }
    None
}

// Raw-text elements end only at their own closing tag. Treating a comparison
// operator or a quoted string as an HTML tag can swallow the rest of the page.
fn after_raw_element<'a>(html: &'a str, name: &str) -> &'a str {
    for (start, _) in html.match_indices("</") {
        let rest = &html[start + 2..];
        if rest
            .get(..name.len())
            .is_some_and(|s| s.eq_ignore_ascii_case(name))
            && rest
                .as_bytes()
                .get(name.len())
                .is_some_and(|b| b.is_ascii_whitespace() || matches!(b, b'>' | b'/'))
        {
            return tag_end(rest).map_or("", |end| &rest[end + 1..]);
        }
    }
    ""
}

fn words(output: &mut String, text: &str) {
    decode(text, |ch| {
        if ch.is_whitespace() {
            if !output.is_empty() && !output.ends_with([' ', '\n']) {
                output.push(' ');
            }
        } else if !ch.is_control() {
            output.push(ch);
        }
    });
}

impl Document {
    /// A small tokenizer shared by the text extractor and the snapshot writer. Only
    /// fixed tag names and escaped text can reach the browser, never source attributes.
    fn parse(mut html: &str, snapshot: bool) -> Self {
        let mut doc = Self::default();
        let mut skip: Option<(String, usize)> = None;
        let mut in_title = false;
        let mut in_head = false;
        while !html.is_empty() {
            if let Some(comment) = html.strip_prefix("<!--") {
                html = comment.split_once("-->").map_or("", |(_, tail)| tail);
                continue;
            }
            if !html.starts_with('<')
                || !html
                    .as_bytes()
                    .get(1)
                    .is_some_and(|b| b.is_ascii_alphabetic() || b"/!?".contains(b))
            {
                let end = html
                    .char_indices()
                    .skip(1)
                    .find(|(_, ch)| *ch == '<')
                    .map_or(html.len(), |(i, _)| i);
                let (text, tail) = html.split_at(end);
                html = tail;
                if skip.is_none() {
                    if in_title {
                        words(doc.title.get_or_insert_with(String::new), text);
                    } else if !in_head {
                        words(&mut doc.text, text);
                        if snapshot {
                            // Preserve character references without decoding them into markup.
                            doc.snapshot.push_str(&text.replace('<', "&lt;"));
                        }
                    }
                }
                continue;
            }
            let Some(end) = tag_end(html) else { break };
            let tag = &html[1..end];
            html = &html[end + 1..];
            let closing = tag.starts_with('/');
            let name = tag
                .trim_start_matches('/')
                .split(['/', ' ', '\n', '\r', '\t', '\x0c'])
                .next()
                .unwrap_or_default()
                .to_ascii_lowercase();
            if matches!(name.as_str(), "script" | "style") {
                if !closing {
                    html = after_raw_element(html, &name);
                }
                continue;
            }
            if let Some((hidden, depth)) = &mut skip {
                if *hidden == name {
                    if closing {
                        *depth -= 1;
                        if *depth == 0 {
                            skip = None;
                        }
                    } else if !tag.ends_with('/') {
                        *depth += 1;
                    }
                }
                continue;
            }
            match name.as_str() {
                "noscript" | "svg" | "template" | "iframe" | "object" => {
                    if !closing && !tag.ends_with('/') {
                        skip = Some((name, 1));
                    }
                    continue;
                }
                "title" => {
                    in_title = !closing;
                    continue;
                }
                "head" => {
                    in_head = !closing;
                    continue;
                }
                "body" => {
                    in_head = false;
                    in_title = false;
                    continue;
                }
                _ if in_head || in_title => continue,
                "a" if !closing => doc.links += 1,
                "button" if !closing => doc.buttons += 1,
                "input" if !closing => doc.inputs += 1,
                "a" | "button" | "input" | "b" | "i" | "em" | "strong" | "code" | "span" => {}
                "p" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "li" | "br" | "div" | "section"
                | "article" | "ul" | "ol" | "main" | "pre" | "blockquote" | "tr" | "td"
                | "table" => {
                    if doc.text.ends_with(' ') {
                        doc.text.pop();
                    }
                    if !doc.text.is_empty() && !doc.text.ends_with('\n') {
                        doc.text.push('\n');
                    }
                    if !closing && name == "li" {
                        doc.text.push_str("- ");
                    }
                }
                _ => continue,
            }
            if snapshot {
                doc.snapshot.push('<');
                if closing {
                    doc.snapshot.push('/');
                }
                doc.snapshot.push_str(&name);
                doc.snapshot.push('>');
            }
        }
        doc.title = doc
            .title
            .map(|title| title.trim().to_owned())
            .filter(|s| !s.is_empty());
        doc.text.truncate(doc.text.trim_end().len());
        doc
    }
}

/// Executes exactly one approved target at a time. Resume a pending redirect by
/// returning its continuation in the original request and the ID in the native context.
pub async fn execute_web_fetch(
    context: &WebToolContext<'_>,
    request: WebFetchRequest,
) -> Result<WebToolOutcome<WebFetchResult>> {
    execute(context, request, None, |page, _, _| Ok(page)).await
}

/// Fetch through the same network gate as `execute_web_fetch`, then render only
/// inert markup in a fresh local profile. No source URL is passed to Chromium.
pub async fn execute_browser_inspect(
    context: &WebToolContext<'_>,
    request: BrowserInspectRequest,
) -> Result<WebToolOutcome<BrowserInspectResult>> {
    let BrowserInspectRequest {
        fetch,
        mode,
        max_output_bytes,
    } = request;
    if max_output_bytes == 0
        || matches!(mode, BrowserInspectMode::Screenshot {width, height}
        if !(1..=4096).contains(&width) || !(1..=4096).contains(&height))
    {
        return Err(WebToolError::InvalidLimit);
    }
    let executable = context.browser_executable.map(Path::to_path_buf);
    execute(
        context,
        fetch,
        Some((mode, max_output_bytes.min(MAX_BYTES), executable)),
        |page, doc, gate| {
            let browser = gate
                .browser
                .as_ref()
                .ok_or(WebToolError::BrowserUnavailable)?;
            browser.render(page, doc, gate)
        },
    )
    .await
}

async fn execute<T: Send + 'static>(
    context: &WebToolContext<'_>,
    mut request: WebFetchRequest,
    inspection: Option<(BrowserInspectMode, usize, Option<PathBuf>)>,
    finish: impl FnOnce(WebFetchResult, Document, &Gate) -> Result<T> + Send + 'static,
) -> Result<WebToolOutcome<T>> {
    if request.max_bytes == 0 {
        return Err(WebToolError::InvalidLimit);
    }
    request.max_bytes = request.max_bytes.min(MAX_BYTES);
    request.timeout = request.timeout.min(Duration::from_secs(30));
    let started = Instant::now();
    let guard = StopOnDrop(NativeToolCancellationToken::default());
    let budget = Arc::new(Budget {
        started,
        deadline: (started + request.timeout).min(context.native.deadline),
        cancellation: context.cancellation.clone(),
        native: context.native.cancellation.clone(),
        dropped: guard.0.clone(),
    });
    budget.check()?;
    let mut target = Target::initial(&mut request)?;
    let caller = Call::from(context);
    if target.hops > 0 && caller.approval.is_none() {
        return Err(WebToolError::ApprovalMismatch);
    }
    let permit = budget
        .bounded(async { WORKERS.acquire().await.map_err(|_| WebToolError::Worker) })
        .await?;
    let worker_budget = Arc::clone(&budget);
    let mut gate = on_worker(&budget, move || {
        worker_budget.check()?;
        let mut caller = caller;
        caller.workspace =
            fs::canonicalize(&caller.workspace).map_err(|_| WebToolError::ApprovalMismatch)?;
        let browser = inspection
            .map(|(mode, output_cap, path)| Browser::open(mode, output_cap, path))
            .transpose()?;
        Ok(Gate {
            caller,
            request,
            browser,
            budget: worker_budget,
            _permit: permit,
        })
    })
    .await?;

    let page = loop {
        let outcome;
        (gate, target, outcome) = on_worker(&budget, move || {
            gate.budget.check()?;
            // A supplied approval belongs only to the current hop.
            let id = gate.caller.approval.take();
            let outcome = gate.authorize(&target, id.as_deref())?;
            gate.budget.check()?;
            Ok((gate, target, outcome))
        })
        .await?;
        if let Some(outcome) = outcome {
            return Ok(outcome);
        }
        match budget.bounded(download(&target.url, &gate)).await? {
            Response::Page(page) => break page,
            Response::Redirect(location) => {
                target.follow(&location, gate.request.allow_loopback)?
            }
        }
    };

    on_worker(&budget, move || {
        gate.budget.check()?;
        let cap = gate.request.max_bytes;
        let text_cap = gate.browser.as_ref().map_or(cap, |b| b.output_cap.min(cap));
        let (page, doc) = page.parse(&target, text_cap, gate.browser.is_some());
        gate.budget.check()?;
        let result = finish(page, doc, &gate)?;
        gate.budget.check()?;
        Ok(WebToolOutcome::Completed(result))
    })
    .await
}

#[cfg(not(windows))]
impl Browser {
    fn open(_: BrowserInspectMode, _: usize, _: Option<PathBuf>) -> Result<Self> {
        Err(WebToolError::BrowserUnavailable)
    }

    fn render(&self, _: WebFetchResult, _: Document, _: &Gate) -> Result<BrowserInspectResult> {
        Err(WebToolError::BrowserUnavailable)
    }
}

#[cfg(test)]
#[test]
fn web_tools_checks_all_resolved_addresses_before_connecting() {
    let public = SocketAddr::from(([93, 184, 216, 34], 80));
    let local = SocketAddr::from(([127, 0, 0, 1], 80));
    let private = SocketAddr::from(([10, 0, 0, 1], 80));
    let blocked = Err(WebToolError::BlockedTarget);
    assert!(check_answers("example.test", &[public], false).is_ok());
    assert!(check_answers("localhost", &[local], true).is_ok());
    assert_eq!(check_answers("localhost", &[local], false), blocked);
    assert_eq!(check_answers("localhost", &[local, public], true), blocked);
    assert_eq!(
        check_answers("example.test", &[public, local], true),
        blocked
    );
    assert_eq!(
        check_answers("example.test", &[public, private], true),
        blocked
    );
    assert_eq!(check_answers("example.test", &[], false), blocked);
    assert_eq!(
        check_answers("example.test", &[public; MAX_ADDRESSES + 1], false),
        blocked
    );
}

#[cfg(windows)]
mod windows_browser {
    use super::*;
    use process_wrap::std::{CommandWrap, CreationFlags, JobObject, KillOnDrop};
    use std::{
        fs::{File, OpenOptions},
        io::{self, Read},
        os::windows::fs::OpenOptionsExt,
        process::{Command, Stdio},
        sync::atomic::AtomicBool,
        thread,
    };
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

    const STDERR_CAP: usize = 64 * 1024;
    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";

    fn discover() -> Option<PathBuf> {
        ["ProgramFiles(x86)", "ProgramFiles", "LOCALAPPDATA"]
            .into_iter()
            .filter_map(std::env::var_os)
            .flat_map(|base| {
                [
                    r"Microsoft\Edge\Application\msedge.exe",
                    r"Google\Chrome\Application\chrome.exe",
                ]
                .map(|path| Path::new(&base).join(path))
            })
            .find(|path| path.is_absolute() && path.is_file())
    }

    struct Profile(PathBuf);

    impl Profile {
        fn create(private_root: &Path) -> Result<Self> {
            let base =
                std::path::absolute(private_root).map_err(|_| WebToolError::BrowserFailed)?;
            fs::create_dir_all(&base).map_err(|_| WebToolError::BrowserFailed)?;
            let mut nonce = [0u8; 16];
            getrandom::fill(&mut nonce).map_err(|_| WebToolError::BrowserFailed)?;
            let path = base.join(format!("flint-web-{:032x}", u128::from_le_bytes(nonce)));
            fs::create_dir(&path).map_err(|_| WebToolError::BrowserFailed)?;
            Ok(Self(path))
        }

        fn cleanup(&mut self) -> Result<()> {
            if self.0.as_os_str().is_empty() {
                return Ok(());
            }
            for attempt in 0..=20 {
                match fs::remove_dir_all(&self.0) {
                    Ok(()) => {
                        self.0.clear();
                        return Ok(());
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        self.0.clear();
                        return Ok(());
                    }
                    Err(_) if attempt < 20 => thread::sleep(Duration::from_millis(25)),
                    Err(_) => return Err(WebToolError::Cleanup),
                }
            }
            Err(WebToolError::Cleanup)
        }
    }

    impl Drop for Profile {
        fn drop(&mut self) {
            if self.cleanup().is_err() {
                eprintln!("isolated browser profile cleanup failed");
            }
        }
    }

    impl Browser {
        pub(super) fn open(
            mode: BrowserInspectMode,
            output_cap: usize,
            path: Option<PathBuf>,
        ) -> Result<Self> {
            let path = path
                .or_else(discover)
                .ok_or(WebToolError::BrowserUnavailable)?;
            if !path.is_absolute()
                || !path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
            {
                return Err(WebToolError::BrowserUnavailable);
            }
            let executable =
                fs::canonicalize(path).map_err(|_| WebToolError::BrowserUnavailable)?;
            // Hold a read-only share through spawn so a different image cannot replace
            // the approved executable during the fetch.
            let image = OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(&executable)
                .map_err(|_| WebToolError::BrowserUnavailable)?;
            Ok(Self {
                executable,
                mode,
                output_cap,
                image,
            })
        }

        pub(super) fn render(
            &self,
            page: WebFetchResult,
            doc: Document,
            gate: &Gate,
        ) -> Result<BrowserInspectResult> {
            // Chromium changes cache ACLs under its user-data directory. On Windows
            // that makes the cache undeletable inside the private history store.
            let mut files = Profile::create(&gate.caller.history)?;
            let mut profile = Profile::create(&std::env::temp_dir())?;
            let result = self.inspect(page, doc, &gate.budget, &files.0, &profile.0);
            profile.cleanup()?;
            files.cleanup()?;
            result
        }

        fn inspect(
            &self,
            mut page: WebFetchResult,
            mut doc: Document,
            budget: &Budget,
            files: &Path,
            profile: &Path,
        ) -> Result<BrowserInspectResult> {
            let source = files.join("snapshot.html");
            let png_file = files.join("screen.png");
            let mut html = String::from(concat!(
                "<!doctype html><html><head><meta charset=utf-8>",
                "<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; ",
                "script-src 'none'; base-uri 'none'; form-action 'none'; frame-src 'none'\">",
                "<meta http-equiv=\"x-dns-prefetch-control\" content=\"off\"><title>"
            ));
            escape(&mut html, page.title.as_deref().unwrap_or_default());
            html.push_str("</title></head><body>");
            html.push_str(&doc.snapshot);
            html.push_str("</body></html>");
            fs::write(&source, html).map_err(|_| WebToolError::BrowserFailed)?;
            let offline = Url::from_file_path(&source).map_err(|_| WebToolError::BrowserFailed)?;
            if offline.host_str().is_some() {
                return Err(WebToolError::BrowserFailed);
            }
            let mut command = Command::new(&self.executable);
            command
                .current_dir(files)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .args([
                    "--headless=new",
                    "--incognito",
                    "--disable-gpu",
                    "--no-first-run",
                    "--no-default-browser-check",
                    "--disable-background-networking",
                    "--disable-component-update",
                    "--disable-sync",
                    "--disable-extensions",
                    "--disable-default-apps",
                    "--disable-javascript",
                    // Blink's scriptEnabled=false also disables the internal DOM
                    // dumper. The allowlisted snapshot and CSP block page scripts.
                    "--blink-settings=imagesEnabled=false",
                    "--no-proxy-server",
                    "--host-resolver-rules=MAP * ~NOTFOUND",
                    "--disable-quic",
                    "--disable-breakpad",
                ])
                .arg(format!("--user-data-dir={}", profile.display()));
            match self.mode {
                BrowserInspectMode::DomSummary => {
                    command.arg("--dump-dom");
                }
                BrowserInspectMode::Screenshot { width, height } => {
                    command
                        .arg(format!("--screenshot={}", png_file.display()))
                        .arg(format!("--window-size={width},{height}"))
                        .arg("--force-device-scale-factor=1");
                }
            }
            command.arg(offline.as_str());
            let current =
                File::open(&self.executable).map_err(|_| WebToolError::BrowserUnavailable)?;
            if crate::permission::file_identity(&current)
                .map_err(|_| WebToolError::BrowserUnavailable)?
                != crate::permission::file_identity(&self.image)
                    .map_err(|_| WebToolError::BrowserUnavailable)?
            {
                return Err(WebToolError::ApprovalMismatch);
            }
            let output = run(command, self.output_cap, budget)?;
            let (png, dimensions) = match self.mode {
                BrowserInspectMode::DomSummary => {
                    let dom =
                        std::str::from_utf8(&output).map_err(|_| WebToolError::BrowserFailed)?;
                    if dom.trim().is_empty() {
                        return Err(WebToolError::BrowserFailed);
                    }
                    doc = Document::parse(dom, false);
                    page.title = doc
                        .title
                        .take()
                        .map(|title| bounded_string(title, self.output_cap, &mut page.truncated));
                    page.text = bounded_string(
                        std::mem::take(&mut doc.text),
                        self.output_cap,
                        &mut page.truncated,
                    );
                    (None, None)
                }
                BrowserInspectMode::Screenshot { width, height } => {
                    let file = File::open(png_file).map_err(|_| WebToolError::InvalidPng)?;
                    let bytes = read_capped(file, self.output_cap, &AtomicBool::new(false))?;
                    if bytes.len() < 33
                        || !bytes.starts_with(PNG)
                        || &bytes[8..16] != b"\0\0\0\rIHDR"
                        || bytes[16..20] != width.to_be_bytes()
                        || bytes[20..24] != height.to_be_bytes()
                    {
                        return Err(WebToolError::InvalidPng);
                    }
                    (Some(bytes), Some((width, height)))
                }
            };
            Ok(BrowserInspectResult {
                page,
                links: doc.links,
                buttons: doc.buttons,
                inputs: doc.inputs,
                png,
                dimensions,
            })
        }
    }

    fn read_capped(reader: impl Read, cap: usize, overflow: &AtomicBool) -> Result<Vec<u8>> {
        let mut data = Vec::new();
        reader
            .take((cap + 1) as u64)
            .read_to_end(&mut data)
            .map_err(|_| WebToolError::BrowserFailed)?;
        if data.len() > cap {
            overflow.store(true, Ordering::Release);
            return Err(WebToolError::OutputLimit);
        }
        Ok(data)
    }

    fn run(command: Command, cap: usize, budget: &Budget) -> Result<Vec<u8>> {
        let mut wrapped = CommandWrap::from(command);
        wrapped
            .wrap(CreationFlags(CREATE_NO_WINDOW))
            .wrap(JobObject)
            .wrap(KillOnDrop);
        budget.check()?;
        let mut child = wrapped.spawn().map_err(|_| WebToolError::BrowserFailed)?;
        let stdout = child.stdout().take().ok_or(WebToolError::BrowserFailed)?;
        let stderr = child.stderr().take().ok_or(WebToolError::BrowserFailed)?;
        let overflow = AtomicBool::new(false);
        thread::scope(|scope| {
            let out = scope.spawn(|| read_capped(stdout, cap, &overflow));
            let err = scope.spawn(|| read_capped(stderr, STDERR_CAP, &overflow));
            let result = loop {
                if let Err(error) = budget.check() {
                    break Err(error);
                }
                if overflow.load(Ordering::Acquire) {
                    break Err(WebToolError::OutputLimit);
                }
                match child.try_wait() {
                    Ok(Some(status)) if status.success() => break Ok(()),
                    Ok(None) => thread::sleep(POLL),
                    _ => break Err(WebToolError::BrowserFailed),
                }
            };
            if result.is_err() && matches!(child.try_wait(), Ok(None)) {
                child
                    .start_kill()
                    .map_err(|_| WebToolError::BrowserFailed)?;
                let limit = Instant::now() + Duration::from_secs(2);
                while child
                    .try_wait()
                    .map_err(|_| WebToolError::BrowserFailed)?
                    .is_none()
                {
                    if Instant::now() >= limit {
                        return Err(WebToolError::BrowserFailed);
                    }
                    thread::sleep(POLL);
                }
            }
            drop(child);
            let stdout = out.join().map_err(|_| WebToolError::Worker)?;
            let stderr = err.join().map_err(|_| WebToolError::Worker)?;
            result?;
            stderr?;
            stdout
        })
    }
}
