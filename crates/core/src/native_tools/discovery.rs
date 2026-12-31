//! One bounded, depth-first ignore stack shared by the three discovery tools.
use super::{
    MAX_GLOB_ENTRIES, NativeToolContext, NativeToolError as Error, NativeTools, git_metadata,
    is_link, lock_directories, lock_parent,
};
use glob::{MatchOptions, Pattern};
use std::{
    fs::{self, File, ReadDir},
    io::{self, Read},
    path::{Path, PathBuf},
};

const MAX_RULE_BYTES: u64 = 256 * 1024;
const MAX_RULES: usize = 8192;
const MAX_OPEN_DIRECTORIES: usize = 128;

pub(super) struct Entry {
    pub path: PathBuf,
    pub metadata: fs::Metadata,
}

struct Directory {
    children: ReadDir,
    // Keep the directory pinned for the lifetime of its iterator on Windows.
    _guard: Option<File>,
}

struct Rule {
    pattern: Pattern,
    include: bool,
    directory: bool,
    anchored: bool,
}

impl Rule {
    fn parse(mut line: &str) -> Option<Self> {
        while line.ends_with(' ') && !line.ends_with("\\ ") {
            line = &line[..line.len() - 1];
        }
        if line.starts_with('#') || line.is_empty() {
            return None;
        }
        let include = line.starts_with('!');
        let line = line.strip_prefix('!').unwrap_or(line);
        let directory = line.ends_with('/');
        let line = line.strip_suffix('/').unwrap_or(line);
        let anchored = line.contains('/');
        let mut chars = line.strip_prefix('/').unwrap_or(line).chars();
        let mut glob = String::new();
        while let Some(c) = chars.next() {
            if c == '\\' {
                glob.push_str(&Pattern::escape(&chars.next()?.to_string()));
            } else {
                glob.push(c);
            }
        }
        Some(Self {
            pattern: Pattern::new(&glob).ok()?,
            include,
            directory,
            anchored,
        })
    }
}

struct Layer {
    root: PathBuf,
    rules: Vec<Rule>,
}

#[derive(Default)]
struct Stack {
    layers: Vec<Layer>,
    bytes: u64,
    count: usize,
}

impl Stack {
    fn enter(&mut self, tools: &NativeTools, dir: &Path) -> Result<(), Error> {
        let path = dir.join(".gitignore");
        let _guard = lock_parent(&path)?;
        if fs::symlink_metadata(&path).is_ok_and(|meta| is_link(&meta)) {
            return Ok(());
        }
        let file = match tools.open_verified_read(&path) {
            Ok(file) => file,
            Err(Error::Io(err)) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err),
        };
        let mut text = String::new();
        self.bytes += file.take(MAX_RULE_BYTES + 1).read_to_string(&mut text)? as u64;
        if self.bytes > 1024 * 1024 || text.len() as u64 > MAX_RULE_BYTES {
            return Err(Error::InvalidInput("ignore files exceed traversal budget"));
        }
        let mut rules = Vec::new();
        for line in text.trim_start_matches('\u{feff}').lines() {
            if line.len() > 4096 || self.count >= MAX_RULES {
                return Err(Error::InvalidInput("too many or oversized ignore patterns"));
            }
            if let Some(rule) = Rule::parse(line) {
                rules.push(rule);
                self.count += 1;
            }
        }
        self.layers.push(Layer {
            root: dir.to_owned(),
            rules,
        });
        Ok(())
    }

    fn hidden(&mut self, path: &Path, directory: bool) -> bool {
        let Some(name) = path.file_name() else {
            return false;
        };
        if git_metadata(name)
            || directory
                && ["node_modules", "target", "dist", ".venv"]
                    .iter()
                    .any(|s| name.eq_ignore_ascii_case(s))
        {
            return true;
        }
        while self
            .layers
            .last()
            .is_some_and(|layer| !path.starts_with(&layer.root))
        {
            self.layers.pop();
        }
        let options = MatchOptions {
            case_sensitive: !cfg!(windows),
            require_literal_separator: true,
            require_literal_leading_dot: false,
        };
        for layer in self.layers.iter().rev() {
            let Ok(relative) = path.strip_prefix(&layer.root) else {
                continue;
            };
            for rule in layer.rules.iter().rev() {
                let target = if rule.anchored {
                    relative
                } else {
                    Path::new(name)
                };
                if (!rule.directory || directory) && rule.pattern.matches_path_with(target, options)
                {
                    return !rule.include;
                }
            }
        }
        false
    }
}

impl NativeTools {
    pub(super) fn discover<'a>(
        &'a self,
        context: &'a NativeToolContext<'_>,
        path: &Path,
        depth: usize,
    ) -> Result<impl Iterator<Item = Result<Entry, Error>> + 'a, Error> {
        let mut stack = Stack::default();
        // Seed all parents for a subdirectory or single-file search. A grant
        // outside the workspace never authorizes reading that file's siblings.
        let inside = path.starts_with(&self.workspace_root);
        let mut excluded = false;
        if inside && path != self.workspace_root {
            let mut dir = self.workspace_root.clone();
            for component in path
                .strip_prefix(&dir)
                .map_err(|_| Error::TargetChanged)?
                .components()
            {
                context.check_active()?;
                stack.enter(self, &dir)?;
                dir.push(component);
                if stack.hidden(&dir, dir != path || path.is_dir()) {
                    excluded = true;
                    break;
                }
            }
        }
        let mut root = (!excluded).then(|| path.to_owned());
        let mut dirs: Vec<Directory> = Vec::new();
        let mut visited = 0;
        let mut next = move || -> Result<Option<Entry>, Error> {
            loop {
                context.check_active()?;
                let path = if let Some(dir) = dirs.last_mut() {
                    let Some(child) = dir.children.next() else {
                        dirs.pop();
                        continue;
                    };
                    child?.path()
                } else if let Some(path) = root.take() {
                    path
                } else {
                    return Ok(None);
                };
                visited += 1;
                if visited > MAX_GLOB_ENTRIES {
                    return Err(Error::InvalidInput(
                        "discovery exceeded its bounded traversal",
                    ));
                }
                // A recursive walker can open a directory before yielding it.
                // Inspect the link itself before opening children or ignore files.
                let level = dirs.len();
                let metadata = fs::symlink_metadata(&path)?;
                if is_link(&metadata) {
                    if level == 0 {
                        return Err(Error::TargetChanged);
                    }
                    continue;
                }
                if level > 0 && stack.hidden(&path, metadata.is_dir()) {
                    continue;
                }
                if metadata.is_dir() && level < depth {
                    if level >= MAX_OPEN_DIRECTORIES {
                        return Err(Error::InvalidInput("discovery depth limit exceeded"));
                    }
                    let mut guards = lock_directories(&path)?;
                    if inside {
                        stack.enter(self, &path)?;
                    }
                    dirs.push(Directory {
                        children: fs::read_dir(&path)?,
                        _guard: guards.pop(),
                    });
                }
                if level > 0 || !metadata.is_dir() {
                    return Ok(Some(Entry { path, metadata }));
                }
            }
        };
        Ok(std::iter::from_fn(move || next().transpose()))
    }
}
