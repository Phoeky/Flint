//! Controlled local recovery and scoped history IPC. No model command input.
use flint_daemon::{LocalHistoryServer, run_headless};
use flint_protocol::WorktreeJob;
use std::{
    env,
    error::Error,
    io::{self, BufRead, Read, Write},
    path::{Path, PathBuf},
};

fn read_job() -> Result<WorktreeJob, Box<dyn Error>> {
    const LIMIT: u64 = 4 * 1024 * 1024;
    let mut bytes = Vec::new();
    io::stdin().lock().take(LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > LIMIT {
        return Err("worktree launch exceeds 4 MiB".into());
    }
    serde_json::from_slice(&bytes).map_err(|_| "invalid worktree job".into())
}

#[cfg(windows)]
fn cli_options(
    options: &[std::ffi::OsString],
) -> Result<(flint_storage::CliAdapter, &[std::ffi::OsString]), Box<dyn Error>> {
    use flint_storage::CliAdapter;
    Ok(match options {
        [flag, rest @ ..] if flag == "--worktree" => (CliAdapter::Review, rest),
        [flag, port, model, rest @ ..] if flag == "--codex-local" => (
            CliAdapter::codex_local(
                port.to_str().ok_or("invalid local port")?.parse()?,
                model.to_str().ok_or("invalid model")?,
            )?,
            rest,
        ),
        _ => (CliAdapter::Ask, options),
    })
}

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    match args.as_slice() {
        #[cfg(windows)]
        [action, pid] if action == "recover-update" => {
            if flint_daemon::recover_update(pid.to_str().ok_or("invalid pid")?.parse()?)? {
                std::process::exit(10);
            }
            Ok(())
        }
        #[cfg(windows)]
        [action] if action == "uninstall-updates" => {
            flint_daemon::uninstall_updates()?;
            Ok(())
        }
        #[cfg(windows)]
        [action] if action == "release-version" => {
            println!("{}", flint_daemon::RELEASE_VERSION);
            Ok(())
        }
        #[cfg(windows)]
        [action, store, project] if action == "cli-status" => {
            let status = flint_daemon::ExecutionWorker::cli_status(Path::new(store), Path::new(project))?;
            println!("{status}");
            Ok(())
        }
        #[cfg(windows)]
        [action, store, project, directory, options @ ..] if action == "inspect-cli" => {
            let (adapter, []) = cli_options(options)? else {
                return Err("invalid inspection options".into());
            };
            let digest = flint_daemon::ExecutionWorker::inspect_cli_adapter(
                Path::new(store), Path::new(project), Path::new(directory), adapter,
            )?;
            println!("{}", blake3::Hash::from(digest).to_hex());
            Ok(())
        }
        #[cfg(windows)]
        [action,store,project,directory, options @ ..] if action=="register-verification" || action=="register-cli" => {
            let (adapter, options) = if action == "register-cli" {
                cli_options(options)?
            } else {
                (flint_storage::CliAdapter::Ask, options)
            };
            let expected = match options {
                [] if !adapter.worktree() => None,
                [flag, digest] if action == "register-cli" && flag == "--expect-blake3" => {
                    let value = digest.to_str().ok_or("invalid BLAKE3 digest")?;
                    Some(*blake3::Hash::from_hex(value).map_err(|_| "invalid BLAKE3 digest")?.as_bytes())
                }
                _ => return Err("invalid registration options".into()),
            };
            let store = Path::new(store);
            if !store.join("history.sqlite3").is_file() {
                return Err("expected an existing private desktop store".into());
            }
            let _private = private_fs::PrivateDir::ensure(store)?;
            run_headless(store,|owner| if action=="register-cli" {
                owner.register_cli_adapter(Path::new(project), Path::new(directory), expected, adapter)
            } else {
                owner.register_verification(Path::new(project),Path::new(directory))
            })?;
            Ok(())
        }
        #[cfg(windows)]
        [action] if action == "apply-update" => {
            flint_daemon::run_updater()?;
            Ok(())
        }
        [action] if action == "desktop-serve" => {
            #[cfg(windows)]
            flint_daemon::cleanup_updater();
            LocalHistoryServer::default_desktop()?.wait()?;
            Ok(())
        }
        [action, store, session, task, repo, parent, ipc, options @ ..] if action == "worktree-serve" => {
            let store = std::path::absolute(store)?;
            let ipc = std::path::absolute(ipc)?;
            let session = session.to_str().ok_or("session must be UTF-8")?;
            let task = task.to_str().ok_or("task must be UTF-8")?;
            let job = match options {
                [flag] if flag == "--start" => Some(read_job()?),
                [] if store.join("history.sqlite3").is_file() => None,
                _ => return Err("expected --start or an existing worktree store".into()),
            };
            let _private = private_fs::PrivateDir::ensure(&store)?;
            run_headless(&store, |worker| {
                worker.serve_worktree(session, task, Path::new(repo), Path::new(parent), &ipc, job)
            })?;
            Ok(())
        }
        [action, store] if action == "recover" => {
            let store = Path::new(store);
            if !store.join("history.sqlite3").is_file() {
                return Err("expected recover and an existing history store".into());
            }
            let interrupted = run_headless(store, |owner| Ok(owner.interrupted_runs()))?;
            println!("interrupted={interrupted}");
            Ok(())
        }
        [action, store, session, ipc_dir] if action == "history-ipc-serve" => {
            let store = Path::new(store);
            if !store.join("history.sqlite3").is_file() {
                return Err("expected history-ipc-serve and an existing history store".into());
            }
            let session = session.to_str().ok_or("session must be UTF-8")?;
            let directory = PathBuf::from(ipc_dir);
            let directory = if directory.is_absolute() {
                directory
            } else {
                env::current_dir()?.join(directory)
            };
            let server = LocalHistoryServer::bind(store, session, &directory)?;
            println!("ready");
            io::stdout().flush()?;
            let mut line = String::new();
            let _ = io::stdin().lock().read_line(&mut line)?;
            server.shutdown()?;
            Ok(())
        }
        _ => Err(
            "usage: flint-daemon recover <store> | cli-status <store> <project> | inspect-cli <store> <project> <directory> [--worktree | --codex-local <port> <model>] | register-cli <store> <project> <directory> [--expect-blake3 <digest> | --worktree --expect-blake3 <digest> | --codex-local <port> <model> --expect-blake3 <digest>] | register-verification <store> <project> <directory> | history-ipc-serve <store> <session> <ipc> | worktree-serve <store> <session> <task> <repository> <parent> <ipc> [--start]"
                .into(),
        ),
    }
}
