//! Only the desktop command dispatcher can start a transfer or arm a restart.
//! A single independent worker owns HTTP, hashing and extraction. Polls never
//! wait for the network or compete with session history for a runtime.
use super::{DesktopReply, Path, Result, rejected, unavailable};
use flint_core::NativeToolCancellationToken;
use flint_protocol::UpdatePhase;
use semver::Version;
use std::{
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

mod package;
mod releases;
mod replace;
use package::Stage;
use releases::Release;
pub use replace::{cleanup_updater, recover_update, run_updater, uninstall_updates};

pub const CURRENT: &str = match option_env!("FLINT_RELEASE_VERSION") {
    Some(version) => version,
    None => "0.1.1-alpha",
};

type Outcome<T> = std::result::Result<T, &'static str>;
const NETWORK: &str = "无法连接 GitHub，请检查网络后重试。";
const DISK: &str = "无法暂存更新，请检查程序目录写入权限和可用空间。";
const INVALID: &str = "更新包校验失败，请重新检查更新。";
const STALE: &str = "更新状态已变化，请重新检查更新。";

enum Finished {
    Checked(Option<Release>),
    Downloaded(Stage),
}

#[derive(Default)]
pub(super) struct Updater {
    worker: Option<JoinHandle<Outcome<Finished>>>,
    stop: NativeToolCancellationToken,
    release: Option<Release>,
    downloaded: Arc<AtomicU32>,
    ready: Option<Stage>,
    error: Option<&'static str>,
}

impl Drop for Updater {
    fn drop(&mut self) {
        self.stop.cancel();
        if let Some(job) = self.worker.take() {
            drop(job.join());
        }
    }
}

impl Updater {
    fn start(
        &mut self,
        task: impl Future<Output = Outcome<Finished>> + Send + 'static,
    ) -> Result<DesktopReply> {
        let stop = self.stop.clone();
        let worker = thread::Builder::new()
            .name("flint-update".into())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|_| NETWORK)?;
                runtime.block_on(async {
                    tokio::select! {
                        result = task => result,
                        _ = async {
                            while !stop.is_cancelled() {
                                tokio::time::sleep(Duration::from_millis(100)).await;
                            }
                        } => Err("更新已取消"),
                    }
                })
            })
            .map_err(unavailable)?;
        self.worker = Some(worker);
        self.error = None;
        Ok(self.status())
    }

    pub(super) fn check(&mut self) -> Result<DesktopReply> {
        if self.worker.is_some() || self.ready.is_some() {
            return Ok(self.status());
        }
        self.release = None;
        self.downloaded.store(0, Ordering::Relaxed);
        self.start(async { releases::check().await.map(Finished::Checked) })
    }

    pub(super) fn download(&mut self, version: &str, store: &Path) -> Result<DesktopReply> {
        let release = self
            .release
            .as_ref()
            .filter(|r| r.version == version)
            .ok_or_else(|| rejected(STALE))?
            .clone();
        if self.worker.is_some() || self.ready.is_some() {
            return Ok(self.status());
        }
        let store = store.to_owned();
        self.downloaded = Arc::default();
        let progress = self.downloaded.clone();
        let stop = self.stop.clone();
        self.start(async move {
            let mut stage = Stage::new(&store).map_err(|_| DISK)?;
            releases::download(&release, &mut stage, &progress).await?;
            stage
                .prepare(&release.version, &stop)
                .map(Finished::Downloaded)
        })
    }

    pub(super) fn status(&mut self) -> DesktopReply {
        if self.worker.as_ref().is_some_and(JoinHandle::is_finished)
            && let Some(worker) = self.worker.take()
        {
            match worker.join().unwrap_or(Err(INVALID)) {
                Ok(Finished::Checked(release)) => self.release = release,
                Ok(Finished::Downloaded(stage)) => self.ready = Some(stage),
                Err(message) => self.error = Some(message),
            }
        }
        let downloaded = self.downloaded.load(Ordering::Relaxed);
        let total = self.release.as_ref().map_or(0, |r| r.size);
        let phase = if self.error.is_some() {
            UpdatePhase::Failed
        } else if self.ready.is_some() {
            UpdatePhase::Ready
        } else if self.worker.is_some() {
            if self.release.is_none() {
                UpdatePhase::Checking
            } else if downloaded == total {
                UpdatePhase::Verifying
            } else {
                UpdatePhase::Downloading
            }
        } else if self.release.is_some() {
            UpdatePhase::Available
        } else {
            UpdatePhase::Current
        };
        DesktopReply::UpdateState {
            phase,
            current_version: CURRENT.into(),
            version: self.release.as_ref().map(|r| r.version.clone()),
            notes: self.release.as_ref().and_then(|r| r.notes.clone()),
            downloaded,
            total,
            error: self.error.map(str::to_owned),
        }
    }

    pub(super) fn require_ready(&self, version: &str) -> Result<()> {
        if self.ready.is_none() || !self.release.as_ref().is_some_and(|r| r.version == version) {
            return Err(rejected(STALE));
        }
        Ok(())
    }

    pub(super) fn apply(&mut self, desktop_pid: u32, cancelled: impl Fn() -> bool) -> Result<()> {
        let stage = self.ready.as_mut().ok_or_else(|| rejected(STALE))?;
        replace::launch(stage, desktop_pid, cancelled)
            .map_err(|_| rejected("无法启动更新，请确认程序目录可写并重试。"))
    }
}
