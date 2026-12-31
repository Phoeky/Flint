//! The owner supervises the process tree and drains bounded display bytes.
//! The platform relay returns its status out of band, never via the PTY.
use super::Capture;
#[cfg(unix)]
use super::posix::PosixPty as Platform;
#[cfg(windows)]
use super::windows::ConPty as Platform;
use process_wrap::std::{ChildWrapper, CommandWrap};
use std::{
    env,
    io::{self, Read, Write},
    ops::ControlFlow,
    process::{Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

pub(super) trait ProcessHost {
    fn own(command: Command) -> CommandWrap;
    fn console(verb: &'static str) -> io::Result<u32>;
    fn release(job: Box<dyn ChildWrapper>, reaped: bool);
}

pub(super) fn owned(command: Command) -> CommandWrap {
    Platform::own(command)
}

pub(super) fn release(job: Box<dyn ChildWrapper>, reaped: bool) {
    Platform::release(job, reaped)
}

const POLL: Duration = Duration::from_millis(5);

#[derive(Debug, PartialEq, Eq)]
pub enum Exit {
    Exited(u32),
    Cancelled,
    TimedOut,
}

impl Capture {
    /// Blocking task-owner entry point. Only the running application image
    /// and a compiled-in relay verb are accepted. Never forward wire input.
    /// The relay must call `relay` before doing any other IO.
    pub fn run(
        self,
        verb: &'static str,
        deadline: Instant,
        mut cancelled: impl FnMut() -> bool,
    ) -> io::Result<Exit> {
        let image = env::current_exe()?;
        let mut cmd = Command::new(&image);
        cmd.arg(verb)
            .env_clear()
            .current_dir(
                image
                    .parent()
                    .ok_or_else(|| io::Error::other("missing image path"))?,
            )
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut wrapped = Platform::own(cmd);
        if cancelled() {
            return Ok(Exit::Cancelled);
        }
        if Instant::now() >= deadline {
            return Ok(Exit::TimedOut);
        }
        let mut job = wrapped.spawn()?;
        let mut output = job
            .stdout()
            .take()
            .ok_or_else(|| io::Error::other("no PTY output"))?;
        let mut result = job
            .stderr()
            .take()
            .ok_or_else(|| io::Error::other("no PTY status"))?;
        let mut pump = Some(
            thread::Builder::new()
                .name("flint-pty-capture".into())
                .spawn(move || copy_chunks(&mut output, |data| self.push(data)))?,
        );
        let outcome = supervise(&mut *job, deadline, &mut cancelled, &mut pump);
        // Release the process tree before joining a potentially blocked reader.
        Platform::release(job, outcome.is_ok());
        let drained = join_pump(pump);
        let status = outcome?;
        drained?;
        match status {
            ControlFlow::Break(reason) => return Ok(reason),
            ControlFlow::Continue(status) if !status.success() => {
                return Err(io::Error::other("PTY relay failed"));
            }
            ControlFlow::Continue(_) => {}
        }
        // Only the relay has this pipe. Never parse status out of the VT stream.
        let mut code = [0; 4];
        result.read_exact(&mut code)?;
        if result.read(&mut [0])? != 0 {
            return Err(io::Error::other("invalid PTY status"));
        }
        Ok(Exit::Exited(u32::from_le_bytes(code)))
    }
}

fn join_pump(pump: Option<thread::JoinHandle<io::Result<()>>>) -> io::Result<()> {
    if let Some(handle) = pump {
        handle
            .join()
            .map_err(|_| io::Error::other("PTY capture panicked"))??;
    }
    Ok(())
}

fn supervise(
    job: &mut dyn ChildWrapper,
    deadline: Instant,
    cancelled: &mut impl FnMut() -> bool,
    pump: &mut Option<thread::JoinHandle<io::Result<()>>>,
) -> io::Result<ControlFlow<Exit, ExitStatus>> {
    loop {
        let status = job.try_wait()?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        let stop = cancelled();
        if stop || remaining.is_zero() {
            if status.is_none() {
                job.start_kill()?;
                let until = Instant::now() + Duration::from_secs(2);
                while job.try_wait()?.is_none() {
                    if Instant::now() >= until {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "PTY job did not drain",
                        ));
                    }
                    thread::sleep(POLL);
                }
            }
            return Ok(ControlFlow::Break(if stop {
                Exit::Cancelled
            } else {
                Exit::TimedOut
            }));
        }
        if let Some(status) = status {
            return Ok(ControlFlow::Continue(status));
        }
        if pump.as_ref().is_some_and(thread::JoinHandle::is_finished) {
            join_pump(pump.take())?;
        }
        thread::sleep(POLL.min(remaining));
    }
}

pub(super) fn copy_chunks(
    reader: &mut dyn Read,
    mut sink: impl FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<()> {
    let mut buf = [0; 16 * 1024];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => sink(&buf[..n])?,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

/// Run in the owned relay. Only a compiled-in verb of this binary is allowed.
pub fn relay(verb: &'static str) -> io::Result<()> {
    let code = Platform::console(verb)?;
    io::stderr().write_all(&code.to_le_bytes())
}
