//! Ask gets only one question. The separate review adapter gets exactly one
//! additional argument, a task checkout. Registration is a trust decision,
//! not OS sandboxing. Keep the image and the exact stdin bound through launch.
use super::codex::{Gate, Route};
use super::*;
use flint_cli_host::ask;
use flint_storage::CliAdapter;
use std::sync::atomic::Ordering;
use std::{
    io::{BufReader, Write},
    process::Stdio,
    sync::Arc,
    thread,
};

#[cfg(windows)]
mod scratch;

#[cfg(not(windows))]
mod scratch {
    use super::*;
    pub(super) fn with_home<T>(
        _: &History,
        _: &str,
        _: impl FnOnce(&Path) -> io::Result<T>,
    ) -> io::Result<T> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

pub struct PinnedCli {
    image: PinnedVerifier,
    input: Vec<u8>,
    review: Option<[u8; 32]>,
    codex: Option<Route>,
}

impl PinnedCli {
    fn bind(
        root: &Path,
        directory: &Path,
        kind: &CliAdapter,
        route: Option<&Route>,
        stop: &NativeToolCancellationToken,
        deadline: Instant,
    ) -> Result<PinnedVerifier, &'static str> {
        if !cfg!(windows)
            || !directory.is_absolute()
            || directory.starts_with(root)
            || root.starts_with(directory)
        {
            return Err("invalid CLI directory");
        }
        let (id, file, args) = match kind {
            CliAdapter::Review => (
                "cli_review",
                "flint-review.exe",
                vec![root.to_str().ok_or("invalid checkout")?.to_owned()],
            ),
            CliAdapter::Ask => ("cli_ask", "flint-ask.exe", Vec::new()),
            CliAdapter::CodexLocal { .. } => (
                "cli_codex",
                "codex.exe",
                route
                    .map(Route::arguments)
                    .transpose()
                    .map_err(|_| "missing local endpoint")?
                    .unwrap_or_default(),
            ),
        };
        let path = directory.join(file);
        let check = CheckCommand::new(id, path.to_str().ok_or("invalid CLI path")?, args);
        if matches!(kind, CliAdapter::CodexLocal { .. }) {
            PinnedVerifier::bind_bounded(root, &check, stop, deadline, 512 * 1024 * 1024)
        } else {
            PinnedVerifier::bind(root, &check, stop, deadline)
        }
    }

    pub fn inspect(
        root: &Path,
        directory: &Path,
        deadline: Instant,
    ) -> Result<[u8; 32], &'static str> {
        Self::inspect_adapter(
            root,
            directory,
            false,
            &NativeToolCancellationToken::default(),
            deadline,
        )
    }

    pub fn inspect_adapter(
        root: &Path,
        directory: &Path,
        review: bool,
        stop: &NativeToolCancellationToken,
        deadline: Instant,
    ) -> Result<[u8; 32], &'static str> {
        Self::inspect_kind(root, directory, &review.into(), stop, deadline)
    }

    pub fn inspect_kind(
        root: &Path,
        directory: &Path,
        kind: &CliAdapter,
        stop: &NativeToolCancellationToken,
        deadline: Instant,
    ) -> Result<[u8; 32], &'static str> {
        Ok(Self::bind(root, directory, kind, None, stop, deadline)?.digest())
    }

    pub fn pin(
        root: &Path,
        directory: &Path,
        digest: [u8; 32],
        prompt: &str,
        stop: &NativeToolCancellationToken,
        deadline: Instant,
    ) -> Result<Self, &'static str> {
        let image = Self::bind(root, directory, &CliAdapter::Ask, None, stop, deadline)?;
        Self::checked(image, digest, prompt, None)
    }

    /// The trusted owner resolves the checkout journal, checks the Git
    /// registration and holds both root identities across launch.
    pub fn pin_review(
        tree: &flint_storage::WorktreeRecord,
        directory: &Path,
        digest: [u8; 32],
        prompt: &str,
        stop: &NativeToolCancellationToken,
        deadline: Instant,
    ) -> Result<Self, &'static str> {
        Self::pin_checkout(
            tree,
            &CliAdapter::Review,
            directory,
            digest,
            prompt,
            stop,
            deadline,
        )
    }

    pub fn pin_checkout(
        tree: &flint_storage::WorktreeRecord,
        kind: &CliAdapter,
        directory: &Path,
        digest: [u8; 32],
        prompt: &str,
        stop: &NativeToolCancellationToken,
        deadline: Instant,
    ) -> Result<Self, &'static str> {
        let route = match kind {
            CliAdapter::Ask => return Err("not a checkout adapter"),
            CliAdapter::Review => None,
            CliAdapter::CodexLocal { port, model } => {
                Some(Route::bind(*port, model).map_err(|_| "local channel unavailable")?)
            }
        };
        let root = Path::new(&tree.checkout);
        if !root.join(".git").is_file() || root == Path::new(&tree.repository) {
            return Err("missing linked checkout");
        }
        let image = Self::bind(root, directory, kind, route.as_ref(), stop, deadline)?;
        let mut hash = blake3::Hasher::new_derive_key("Flint read-only CLI checkout v1");
        for value in [
            &tree.repository,
            &tree.checkout,
            &tree.branch,
            &tree.base_commit,
        ] {
            hash.update(&(value.len() as u64).to_le_bytes());
            hash.update(value.as_bytes());
        }
        let mut program = Self::checked(image, digest, prompt, Some(*hash.finalize().as_bytes()))?;
        program.codex = route;
        Ok(program)
    }

    pub fn codex_route(&self) -> Option<(u16, &str)> {
        self.codex.as_ref().map(|r| (r.port, r.model.as_str()))
    }

    fn checked(
        image: PinnedVerifier,
        digest: [u8; 32],
        prompt: &str,
        review: Option<[u8; 32]>,
    ) -> Result<Self, &'static str> {
        if image.digest() != digest {
            return Err("registered CLI image has changed");
        }
        let input = ask::question(prompt).map_err(|_| "invalid CLI question")?;
        Ok(Self {
            image,
            input,
            review,
            codex: None,
        })
    }

    pub fn check(&self) -> &CheckCommand {
        &self.image.command
    }

    pub fn fingerprint(&self) -> [u8; 32] {
        let mut hash = blake3::Hasher::new_derive_key("Flint read-only CLI v1");
        hash.update(&self.image.fingerprint());
        hash.update(&self.image.digest());
        if let Some(tree) = &self.review {
            hash.update(tree);
        }
        if let Some((port, model)) = self.codex_route() {
            hash.update(&port.to_le_bytes());
            hash.update(&(model.len() as u64).to_le_bytes());
            hash.update(model.as_bytes());
        }
        hash.update(&self.input);
        *hash.finalize().as_bytes()
    }

    pub fn launch(
        self,
        history: &mut History,
        request: &PermissionRequestRecord,
        deadline: Instant,
        cancellation: &NativeToolCancellationToken,
        on_consumed: impl FnOnce() -> Result<(), StopHookError>,
        on_line: impl Fn(&str) -> io::Result<()> + Send + Sync + 'static,
    ) -> Result<(CheckResult, Option<String>), StopHookError> {
        let check = &self.image.command;
        let path = &self.image.binding.image.path;
        let root = &self.image.root;
        let blocked = || {
            (
                CheckResult {
                    check_id: check.id.clone(),
                    exit_code: None,
                    cancelled: cancellation.is_cancelled(),
                    timed_out: Instant::now() >= deadline,
                    summary: "CLI was not authorized or changed before launch".into(),
                },
                None,
            )
        };
        let Ok(_locks) = lock_launch_paths(root, path) else {
            return Ok(blocked());
        };
        if request.target != check.program
            || request.operation != check.id
            || request.arguments != check.args
            || request.operation_fingerprint != self.fingerprint()
            || !matches!(
                self.image
                    .binding
                    .revalidate(root, &self.image.directory, check),
                Ok(true)
            )
            || cancellation.is_cancelled()
            || Instant::now() >= deadline
            || !history.consume_permission_request(
                &request.request_id,
                &request.session_id,
                &request.task_id,
                self.fingerprint(),
                super::super::unix_time_ms()?,
            )?
        {
            return Ok(blocked());
        }
        on_consumed()?;
        if cancellation.is_cancelled() || Instant::now() >= deadline {
            return Ok(blocked());
        }
        let mut command = Command::new(path);
        command
            .args(&check.args)
            .current_dir(
                path.parent()
                    .ok_or_else(|| StopHookError::Runner("invalid CLI directory".into()))?,
            )
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let result = match self.codex {
            Some(route) => scratch::with_home(history, &request.request_id, |home| {
                route.invoke(
                    home,
                    command,
                    &self.input,
                    deadline,
                    cancellation,
                    Arc::new(on_line),
                )
            }),
            None => pump(
                command,
                &self.input,
                deadline,
                cancellation,
                Arc::new(on_line),
                None,
            ),
        };
        let result =
            result.and_then(|(code, text)| Ok((code, text.as_deref().map(redact).transpose()?)));
        let (exit_code, answer, diagnostic) = match result {
            Ok((Some(0), None)) => (
                Some(0),
                None,
                "CLI exited with code 0 but the response was invalid".into(),
            ),
            Ok((code, answer)) => (code, answer, "CLI process did not exit successfully".into()),
            Err(error) => (
                None,
                None,
                format!("CLI launch or channel failure: {:?}", error.kind()),
            ),
        };
        let timed_out = Instant::now() >= deadline;
        let cancelled = cancellation.is_cancelled();
        let valid = !cancelled && !timed_out && exit_code == Some(0) && answer.is_some();
        let result = CheckResult {
            check_id: check.id.clone(),
            cancelled,
            timed_out,
            // A clean exit without a valid response cannot pass a check.
            exit_code: if exit_code == Some(0) && !valid {
                None
            } else {
                exit_code
            },
            summary: if cancelled {
                "CLI cancelled".into()
            } else if timed_out {
                "CLI timed out".into()
            } else if valid {
                "CLI response validated".into()
            } else {
                diagnostic
            },
        };
        Ok((result, answer.filter(|_| valid)))
    }
}

pub(super) fn pump(
    command: Command,
    input: &[u8],
    deadline: Instant,
    stop: &NativeToolCancellationToken,
    sink: super::super::display::Sink,
    gate: Option<Gate<'_>>,
) -> io::Result<(Option<i32>, Option<String>)> {
    use super::super::{POLL_INTERVAL, display::Lines, terminate_process_tree};
    #[cfg(windows)]
    let mut child = {
        use process_wrap::std::{CommandWrap, CreationFlags, JobObject, KillOnDrop};
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
        let mut wrapped = CommandWrap::from(command);
        wrapped
            .wrap(CreationFlags(CREATE_NO_WINDOW))
            .wrap(JobObject)
            .wrap(KillOnDrop);
        if stop.is_cancelled() || Instant::now() >= deadline {
            return Err(io::ErrorKind::Interrupted.into());
        }
        wrapped.spawn()?
    };
    #[cfg(windows)]
    let pipes = (
        child.stdin().take(),
        child.stdout().take(),
        child.stderr().take(),
    );
    #[cfg(not(windows))]
    let (mut child, pipes) = {
        let mut command = command;
        let mut child = command.spawn()?;
        let pipes = (child.stdin.take(), child.stdout.take(), child.stderr.take());
        (child, pipes)
    };
    // All handles, including the job, live inside the scope so even partial
    // thread startup failure closes the job before waiting on a blocked pipe.
    thread::scope(move |scope| {
        let (Some(mut stdin), Some(stdout), stderr) = pipes else {
            return Err(io::Error::other("missing CLI pipes"));
        };
        let rejected = gate.as_ref().map(|g| g.rejected);
        if stderr.is_none() && gate.is_none() {
            return Err(io::Error::other("missing CLI stderr"));
        }
        let send = thread::Builder::new().spawn_scoped(scope, move || stdin.write_all(input))?;
        let receive = thread::Builder::new().spawn_scoped(scope, move || {
            let mut stdout = BufReader::new(stdout);
            let answer = if let Some(gate) = gate {
                let result = flint_cli_host::codex::answer(&mut stdout, || {
                    gate.started
                        .send(())
                        .map_err(|_| io::ErrorKind::Interrupted.into())
                });
                if result.is_err() {
                    gate.rejected.store(true, Ordering::Release);
                }
                result
            } else {
                ask::answer(&mut stdout)
            };
            if answer
                .as_ref()
                .is_err_and(|e| e.kind() == io::ErrorKind::InvalidData)
            {
                // Closing the pipe on a rejected frame can make a later write
                // change the adapter's exit code. Discard until EOF while the
                // owner still enforces cancellation and the original deadline.
                io::copy(&mut stdout, &mut io::sink())?;
            }
            answer
        })?;
        let display = thread::Builder::new().spawn_scoped(scope, move || {
            use std::io::Read;
            let Some(mut stderr) = stderr else {
                return Ok::<(), io::Error>(());
            };
            let mut lines = Lines::new(sink);
            let mut buffer = [0; 16384];
            loop {
                let size = stderr.read(&mut buffer)?;
                if size == 0 {
                    return lines.finish();
                }
                lines.accept(&buffer[..size])?;
            }
        })?;
        let status = loop {
            let status = child.try_wait()?;
            let remaining = deadline.saturating_duration_since(Instant::now());
            if stop.is_cancelled()
                || remaining.is_zero()
                || rejected.is_some_and(|r| r.load(Ordering::Acquire))
            {
                if status.is_none() {
                    terminate_process_tree(&mut child)?;
                }
                break None;
            }
            if let Some(status) = status {
                break Some(status);
            }
            thread::sleep(POLL_INTERVAL.min(remaining));
        };
        drop(child);
        let sent = send.join();
        let received = receive.join();
        let displayed = display.join();
        let failed = |_| io::Error::other("CLI pipe failed");
        sent.map_err(failed)??;
        displayed.map_err(failed)??;
        let answer = received.map_err(failed)?;
        let code = status.and_then(|s| s.code());
        if code != Some(0) {
            return Ok((code, None));
        }
        let text = match answer {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::InvalidData => return Ok((code, None)),
            Err(error) => return Err(error),
        };
        Ok((code, Some(text)))
    })
}

fn redact(text: &str) -> io::Result<String> {
    // Redact after joining fragments so labels cannot straddle frames.
    let mut safe = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        safe.push_str(&super::super::redact_line(line.trim_end_matches('\n')));
        if line.ends_with('\n') {
            safe.push('\n');
        }
        if safe.len() > ask::MAX_ANSWER {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
    Ok(safe)
}
