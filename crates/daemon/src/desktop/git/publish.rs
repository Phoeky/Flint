//! No network access during discovery, proposal, refusal or invalidation.
use super::*;
use crate::worktree::{
    catalog::{component, display_url},
    git_process,
};

fn unsupported() -> flint_protocol::BackendError {
    rejected("仅支持单个无内嵌凭据的 HTTPS 或 Git SSH 地址，请在本机配置凭据管理器或 SSH")
}

// The actual destination must round-trip to the disclosure, with only the
// conventional SSH account and transport syntax normalized.
fn destination(raw: &str) -> Result<(String, String)> {
    let display = display_url(raw).ok_or_else(unsupported)?;
    let endpoint = if let Some(path) = display.strip_prefix("ssh://") {
        let (host, repo) = path.split_once('/').ok_or_else(unsupported)?;
        if raw == format!("git@{host}:{repo}") || raw == format!("ssh://git@{path}") {
            raw.to_owned()
        } else {
            return Err(unsupported());
        }
    } else if raw == display && display.starts_with("https://") {
        raw.to_owned()
    } else {
        return Err(unsupported());
    };
    let host = display.split('/').nth(2).ok_or_else(unsupported)?;
    if host.starts_with('-') || host.starts_with('.') || host.contains("..") {
        return Err(unsupported());
    }
    Ok((display, endpoint))
}

fn compare_url(display: &str, branch: &str, base: &str) -> Option<String> {
    let repo = display
        .strip_prefix("https://github.com/")
        .or_else(|| display.strip_prefix("ssh://github.com/"))?;
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    if repo.split('/').count() != 2 {
        return None;
    }
    let range = if base.is_empty() {
        branch.to_owned()
    } else {
        format!("{base}...{branch}")
    };
    Some(format!(
        "https://github.com/{repo}/compare/{range}?expand=1"
    ))
}

impl Plan {
    pub(super) fn publish(&mut self, remote: &str, source: &str, target: &str) -> Result<()> {
        validate_branch(source)?;
        validate_branch(target)?;
        if !component(remote) || remote.starts_with('-') || remote.contains("..") {
            return Err(unsupported());
        }
        let config = self.read(
            &self.repo,
            &["config", "--local", "--no-includes", "--null", "--list"],
        )?;
        let mut url = None;
        let mut push_url = None;
        for item in config.split_terminator('\0') {
            let (key, value) = item.split_once('\n').unwrap_or((item, ""));
            if key.starts_with("url.") || key == format!("remote.{remote}.mirror") {
                return Err(unsupported());
            }
            let field = if key == format!("remote.{remote}.url") {
                &mut url
            } else if key == format!("remote.{remote}.pushurl") {
                &mut push_url
            } else {
                continue;
            };
            if field.replace(value).is_some() {
                return Err(unsupported());
            }
        }
        let (display, endpoint) = destination(push_url.or(url).ok_or_else(unsupported)?)?;
        let head = self.read(
            &self.repo,
            &[
                "rev-parse",
                "--verify",
                &format!("refs/heads/{source}^{{commit}}"),
            ],
        )?;
        let tracking = format!("refs/remotes/{remote}/{target}");
        let refs = self.read(
            &self.repo,
            &[
                "for-each-ref",
                "--format=%(refname)%00%(objectname)%00%(symref)",
                &tracking,
            ],
        )?;
        let base = if refs.is_empty() {
            ""
        } else {
            let mut fields = refs.split('\0');
            if fields.next() != Some(tracking.as_str()) {
                return Err(stale());
            }
            let oid = fields.next().filter(|v| valid_hash(v)).ok_or_else(stale)?;
            if fields.next() != Some("") || fields.next().is_some() {
                return Err(stale());
            }
            self.read(&self.repo, &["merge-base", "--is-ancestor", oid, &head])
                .map_err(|_| rejected("本地远端跟踪分支已分叉，禁止强制推送"))?;
            oid
        };
        self.commits = commits(&self.git, &self.repo, base, &head)
            .map_err(|_| rejected("无法完整披露提交范围，请检查本地跟踪分支"))?;
        if self.commits.is_empty() || self.commits.len() > 120 {
            return Err(rejected("没有待发布提交或超出单次完整披露上限"));
        }
        self.before = head;
        self.operation = "git_push";
        self.target = display;
        self.binding = endpoint;
        self.arguments = vec![
            remote.to_owned(),
            source.to_owned(),
            target.to_owned(),
            base.to_owned(),
            self.before.to_owned(),
        ];
        self.impact = "将以上源分支提交发布到指定远端目标分支，仅允许新建或快进。";
        self.risk =
            "提交内容将对远端读者可见。批准后才会连接远端，使用本机凭据，目标基准不一致时停止。";
        Ok(())
    }

    pub(super) fn push(
        &self,
        branch: &str,
        store: &Path,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(String, Option<String>)> {
        let objects = self.repo.join(".git/objects");
        if std::fs::canonicalize(&objects).map_err(unavailable)? != objects
            || objects
                .to_string_lossy()
                .contains(if cfg!(windows) { ';' } else { ':' })
            || objects
                .join("info/alternates")
                .try_exists()
                .map_err(unavailable)?
        {
            return Err(unsupported());
        }
        let tmp = tempfile::Builder::new()
            .prefix("git-transfer-")
            .tempdir_in(store)
            .map_err(unavailable)?;
        let root = tmp.path();
        let format = if self.before.len() == 64 {
            "--object-format=sha256"
        } else {
            "--object-format=sha1"
        };
        self.git
            .read(root, &["init", "--bare", "--quiet", "--template=", format])
            .map_err(unavailable)?;
        let run = |args: &[&str]| {
            let remaining = self
                .git
                .deadline
                .checked_duration_since(Instant::now())
                .ok_or_else(stale)?;
            git_process(root, args, remaining, cancelled, Some(&objects))
                .map_err(|_| rejected("远端未确认操作结果，请核对认证、网络和远端分支，勿自动重试"))
        };
        let target = format!("refs/heads/{branch}");
        let base = &self.arguments[3];
        let expected = if base.is_empty() {
            String::new()
        } else {
            format!("{base}\t{target}")
        };
        let options = [
            "-c",
            "credential.helper=manager",
            "-c",
            "http.followRedirects=false",
        ];
        let query = [
            options.as_slice(),
            &["ls-remote", "--refs", "--", &self.binding, &target],
        ]
        .concat();
        if run(&query)? != expected {
            return Err(rejected("远端目标已变化，请更新本地跟踪信息并重新审阅"));
        }
        let spec = format!("{}:{target}", self.before);
        let args = [
            options.as_slice(),
            &[
                "push",
                "--porcelain",
                "--no-follow-tags",
                "--recurse-submodules=no",
                "--",
                &self.binding,
                &spec,
            ],
        ]
        .concat();
        let result = run(&args)?;
        if !result.lines().any(|line| {
            matches!(line.as_bytes().first(), Some(b' ' | b'*'))
                && line.split('\t').nth(1) == Some(spec.as_str())
        }) {
            return Err(rejected("未能确认远端快进结果，请核对目标分支"));
        }
        tmp.close().map_err(unavailable)?;
        Ok((
            self.before.to_owned(),
            compare_url(&self.target, branch, base),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn display_and_approved_transport_must_agree() {
        for raw in [
            "file:///tmp/project",
            "http://example.invalid/org/repo",
            "ext::helper",
            "https://example.invalid/org/repo?a=b",
            "ssh://example.invalid/org/repo",
            "git@-option:repo",
        ] {
            assert!(destination(raw).is_err());
        }
        let (display, _) = destination("git@github.com:org/repo.git").expect("ssh");
        assert_eq!(
            compare_url(&display, "topic", "").as_deref(),
            Some("https://github.com/org/repo/compare/topic?expand=1")
        );
        assert_eq!(
            compare_url("https://example.invalid/team/repo", "main", ""),
            None
        );
    }
}
