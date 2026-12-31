use super::{Test, fixture, git};
use flint_daemon::{LocalHistoryClient, LocalHistoryEndpoint, LocalIpcError};
use flint_protocol::{
    BackendError, EventDelta, EventPage, EventQuery, FileWrite, HistoryPage, HistoryQuery, Payload,
    TaskState, WireU64, WorktreeJob,
};
use flint_storage::{History, StopHookRunState};
use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const RUN: &str = "worktree:7:session:build";
type Result<T> = std::result::Result<T, Box<dyn Error>>;

struct Daemon(Child);

impl Daemon {
    fn start(root: &Path, job: Option<&WorktreeJob>) -> Result<Self> {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_flint-daemon"));
        cmd.arg("worktree-serve")
            .arg(root.join("store"))
            .args(["session", "build"])
            .arg(root.join("主仓库"))
            .arg(root.join("pool"))
            .arg(root.join("ipc"))
            .stdin(Stdio::null());
        if job.is_some() {
            cmd.arg("--start").stdin(Stdio::piped());
        }
        let mut daemon = Self(cmd.spawn()?);
        if let Some(job) = job {
            let input = daemon.0.stdin.take().ok_or("missing bootstrap pipe")?;
            serde_json::to_writer(input, job)?;
        }
        Ok(daemon)
    }

    fn until(&mut self, ready: impl Fn() -> Result<bool>) -> Test {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(status) = self.0.try_wait()? {
                return Err(format!("worktree daemon exited early ({status})").into());
            }
            if ready()? {
                return Ok(());
            }
            if Instant::now() > deadline {
                return Err("worktree daemon did not reach checkpoint".into());
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn connect(&mut self, root: &Path) -> Result<LocalHistoryClient> {
        let ipc = root.join("ipc");
        self.until(|| Ok(ipc.is_dir()))?;
        let endpoint = LocalHistoryEndpoint::for_directory(&ipc)?;
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            match LocalHistoryClient::connect(&endpoint) {
                Ok(client) => return Ok(client),
                Err(error) if self.0.try_wait()?.is_some() || Instant::now() > deadline => {
                    return Err(error.into());
                }
                Err(_) => thread::sleep(Duration::from_millis(10)),
            }
        }
    }

    fn kill(mut self) -> Test {
        self.0.kill()?;
        assert!(!self.0.wait()?.success());
        Ok(())
    }

    fn rejected(mut self) -> Test {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = self.0.try_wait()? {
                assert!(!status.success());
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err("invalid launch created a resident daemon".into());
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if let Ok(None) = self.0.try_wait() {
            self.0.kill().expect("kill fixture daemon");
            self.0.wait().expect("reap fixture daemon");
        }
    }
}

fn prepare() -> Result<(tempfile::TempDir, PathBuf, WorktreeJob)> {
    let target = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target");
    fs::create_dir_all(&target)?;
    let dir = tempfile::tempdir_in(target.canonicalize()?)?;
    let root = dir.path();
    fixture(&root.join("主仓库"))?;
    fs::create_dir(root.join("pool"))?;
    let store = root.join("store");
    let _private = private_fs::PrivateDir::ensure(&store)?;
    let mut db = History::open(&store)?;
    let batch = db.begin()?;
    batch.add_turn("session", 1, "之前的问题", "之前的回答")?;
    batch.commit()?;
    db.enable_code_tasks()?;
    let job = WorktreeJob {
        prompt: "按顺序更新四个文件".into(),
        writes: ["source.txt", "第二步.txt", "第三步.txt", "last.txt"]
            .into_iter()
            .map(|name| FileWrite {
                name: name.into(),
                text: format!("写入 {name}"),
            })
            .collect(),
    };
    Ok((dir, store, job))
}

fn turns(client: &mut LocalHistoryClient) -> Result<HistoryPage> {
    let request = HistoryQuery {
        session_id: "session".into(),
        before: None,
        limit: 50,
    };
    Ok(serde_json::from_slice(
        &client.query(&serde_json::to_vec(&request)?)?,
    )?)
}

fn events(client: &mut LocalHistoryClient, mut after: u64) -> Result<Vec<EventDelta>> {
    let mut result = Vec::new();
    loop {
        let request = EventQuery {
            session_id: "session".into(),
            after: WireU64(after),
            limit: 3,
        };
        let bytes = client.query(&serde_json::to_vec(&request)?)?;
        let page: EventPage = serde_json::from_slice(&bytes)?;
        assert!(page.events.len() <= 3);
        assert!(!page.events.is_empty() || page.head.0 == after);
        for event in page.events {
            after += 1;
            assert_eq!(event.sequence.0, after);
            assert_eq!(event.task_id, "build");
            result.push(event);
        }
        if after == page.head.0 {
            return Ok(result);
        }
    }
}

#[test]
fn kill_third_write_reconnect_and_never_replay() -> Test {
    let (dir, store, job) = prepare()?;
    let root = dir.path();
    let tree = root.join("pool/flint-build");
    // Delay only the real third completion transaction, after write + sync_all.
    // All application code and the executable are identical to normal startup.
    let db = rusqlite::Connection::open(store.join("history.sqlite3"))?;
    db.execute_batch(
        "CREATE TRIGGER hold_third BEFORE UPDATE OF completed_at_ms ON native_effects
         WHEN NEW.call_id='worktree:7:session:build:3' BEGIN
         SELECT (WITH RECURSIVE delay(i) AS (VALUES(1) UNION ALL
                 SELECT i+1 FROM delay WHERE i<1000000000) SELECT max(i) FROM delay);
         END;",
    )?;
    let mut daemon = Daemon::start(root, Some(&job))?;
    let observer = History::read_only(&store)?;
    daemon.until(|| {
        Ok(tree.join("第三步.txt").is_file()
            && observer
                .unconfirmed_native_effect("session", "build")?
                .is_some_and(|intent| intent.call_id == format!("{RUN}:3")))
    })?;
    let mut client = daemon.connect(root)?;
    let before = turns(&mut client)?;
    assert_eq!(before.turns.len(), 2);
    assert_eq!(before.turns[0].user_text, job.prompt);
    assert_eq!(before.turns[1].assistant_text, "之前的回答");
    let prefix = events(&mut client, 0)?;
    assert!(matches!(&prefix.last().ok_or("no events")?.payload,
        Payload::ToolStarted {call_id, ..} if *call_id == format!("{RUN}:3")));
    let cursor = prefix.len() as u64;
    let plan = observer.code_plan(RUN)?.ok_or("missing plan")?;
    assert_eq!(plan.steps.len(), 4);
    let mut snapshots = Vec::new();
    for step in &plan.steps[..2] {
        assert!(step.completed_sequence.is_some());
        let id = step.snapshot_id.as_deref().ok_or("missing snapshot id")?;
        snapshots.push(observer.snapshot(id)?.ok_or("missing snapshot")?);
    }
    assert!(snapshots[0].files[0].existed);
    assert!(!snapshots[1].files[0].existed);
    assert_eq!(plan.steps[2].started_sequence, Some(cursor as i64));
    assert!(plan.steps[2].completed_sequence.is_none());
    assert!(plan.steps[3].started_sequence.is_none());
    let intent = observer
        .unconfirmed_native_effect("session", "build")?
        .ok_or("missing third intent")?;
    let third_snapshot = observer
        .snapshot(&intent.snapshot_id)?
        .ok_or("missing third snapshot")?;
    let mut files = Vec::new();
    for write in &job.writes[..3] {
        let path = tree.join(&write.name);
        assert_eq!(fs::read_to_string(&path)?, write.text);
        files.push((path.clone(), fs::metadata(path)?.modified()?));
    }
    let pid = daemon.0.id();
    Daemon::start(root, None)?.rejected()?;
    daemon.kill()?;
    assert!(turns(&mut client).is_err());
    drop(client);
    db.execute_batch("DROP TRIGGER hold_third")?;
    drop(db);
    drop(observer);
    let mut restarted = Daemon::start(root, None)?;
    let mut client = restarted.connect(root)?;
    assert_eq!(turns(&mut client)?, before);
    let tail = events(&mut client, cursor)?;
    assert_eq!(tail.len(), 2);
    assert!(matches!(
        tail[0].payload,
        Payload::TaskStateChanged {
            state: TaskState::Recovering
        }
    ));
    assert!(
        matches!(&tail[1].payload, Payload::Error { code, retryable: false, .. } if code == "write_unconfirmed")
    );
    let all = events(&mut client, 0)?;
    assert_eq!(all[..prefix.len()], prefix);
    assert_eq!(all[prefix.len()..], tail);
    println!(
        "killed pid={pid} during step 3, restarted pid={}, confirmed=2 cursor={cursor} replay={}",
        restarted.0.id(),
        tail.len()
    );
    drop(client);
    restarted.kill()?;
    Daemon::start(root, Some(&job))?.rejected()?;
    let mut again = Daemon::start(root, None)?;
    let mut client = again.connect(root)?;
    assert_eq!(turns(&mut client)?, before);
    assert_eq!(events(&mut client, 0)?, all);
    let db = History::read_only(&store)?;
    assert_eq!(db.execution_state(RUN)?, Some(TaskState::Recovering));
    assert!(db.stop_hook_run(RUN)?.is_none());
    assert!(db.code_plan(RUN)?.as_ref() == Some(&plan));
    assert!(db.unconfirmed_native_effect("session", "build")?.as_ref() == Some(&intent));
    for snapshot in snapshots.iter().chain([&third_snapshot]) {
        assert!(db.snapshot(&snapshot.snapshot_id)?.as_ref() == Some(snapshot));
    }
    assert_eq!(git(&tree, &["branch", "--show-current"])?, plan.tree.branch);
    assert_eq!(git(&tree, &["rev-parse", "HEAD"])?, plan.tree.base_commit);
    assert_eq!(tree.canonicalize()?, Path::new(&plan.tree.checkout));
    for ((path, time), write) in files.iter().zip(&job.writes) {
        assert_eq!(fs::read_to_string(path)?, write.text);
        assert_eq!(fs::metadata(path)?.modified()?, *time);
    }
    assert!(!tree.join("last.txt").exists());
    assert_eq!(
        fs::read_to_string(root.join("主仓库/source.txt"))?,
        "未提交内容"
    );
    assert_eq!(fs::read_to_string(tree.join("AGENTS.md"))?, "当前规则");
    assert_eq!(fs::read_to_string(tree.join(".gitignore"))?, "generated/");
    again.kill()
}

#[test]
fn disconnected_client_does_not_stop_verification_or_allow_new_writes() -> Test {
    let (dir, store, job) = prepare()?;
    let mut daemon = Daemon::start(dir.path(), Some(&job))?;
    let mut client = daemon.connect(dir.path())?;
    let invalid = [
        serde_json::to_vec(&job)?,
        serde_json::to_vec(&EventQuery {
            session_id: "foreign".into(),
            after: WireU64(0),
            limit: 3,
        })?,
        serde_json::to_vec(&EventQuery {
            session_id: "session".into(),
            after: WireU64(u64::MAX),
            limit: 3,
        })?,
    ];
    for request in invalid {
        assert!(matches!(
            client.query(&request),
            Err(LocalIpcError::Backend(BackendError::Rejected { .. }))
        ));
    }
    drop(client);
    let db = History::read_only(&store)?;
    daemon.until(|| Ok(db.execution_state(RUN)? == Some(TaskState::AwaitingReview)))?;
    let run = db.stop_hook_run(RUN)?.ok_or("missing stop hook")?;
    assert_eq!(run.state, StopHookRunState::Passed);
    assert_eq!(run.checks.len(), job.writes.len());
    let mut client = daemon.connect(dir.path())?;
    let log = events(&mut client, 0)?;
    assert!(matches!(
        log.last().ok_or("missing final event")?.payload,
        Payload::TaskStateChanged {
            state: TaskState::AwaitingReview
        }
    ));
    assert!(events(&mut client, log.len() as u64)?.is_empty());
    drop(client);
    daemon.kill()?;
    let tree = dir.path().join("pool/flint-build");
    git(&tree, &["switch", "-qc", "reviewer"])?;
    let mut restarted = Daemon::start(dir.path(), None)?;
    let mut client = restarted.connect(dir.path())?;
    let tail = events(&mut client, log.len() as u64)?;
    assert!(
        matches!(tail.as_slice(), [EventDelta { payload: Payload::Error {code, ..}, .. }] if code == "checkout_mismatch")
    );
    assert_eq!(git(&tree, &["branch", "--show-current"])?, "reviewer");
    assert_eq!(db.stop_hook_run(RUN)?, Some(run));
    restarted.kill()
}

#[test]
fn reject_unsafe_launch_before_provisioning() -> Test {
    let (dir, store, mut job) = prepare()?;
    for name in [
        "../outside",
        "C:redirect",
        ".git",
        "AGENTS.md",
        "NUL.txt",
        "source.TXT",
    ] {
        job.writes[1].name = name.into();
        Daemon::start(dir.path(), Some(&job))?.rejected()?;
    }
    assert!(!dir.path().join("pool/flint-build").exists());
    assert!(History::read_only(&store)?.code_plan(RUN)?.is_none());
    Ok(())
}
