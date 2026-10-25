use crate::model::{Format, Source};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    env, fs,
    path::{Path, PathBuf},
    sync::{Condvar, Mutex},
    thread,
};
use walkdir::{DirEntry, WalkDir};

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub roots: Vec<PathBuf>,
    #[serde(default)]
    pub sources: Vec<Source>,
}

#[derive(Debug, Default, Serialize)]
pub struct Discovery {
    pub sources: Vec<Source>,
    pub warnings: Vec<String>,
}

pub fn home() -> Result<PathBuf> {
    env::var_os("HOME")
        .map(PathBuf::from)
        .context("HOME is unset; provide --root and --db")
}

fn allowed(entry: &DirEntry) -> bool {
    !entry.file_type().is_dir() || entry.depth() == 0 || allowed_dir(entry.path())
}

fn allowed_dir(path: &Path) -> bool {
    !matches!(
        path.file_name().and_then(|n| n.to_str()).unwrap_or(""),
        ".git"
            | "node_modules"
            | "target"
            | ".cargo"
            | ".rustup"
            | ".cache"
            | ".gradle"
            | ".npm"
            | ".nix-profile"
            | ".nix-defexpr"
            | "chrome-profiles"
            | "chromium"
            | "chromium-headless"
            | "firefox"
            | "Steam"
            | "shadercache"
    ) && !path.ends_with("go/pkg")
}

fn classify(path: &Path) -> Option<Format> {
    let name = path.file_name()?.to_str()?;
    let text = path.to_string_lossy();
    let has = |s: &str| text.contains(s);
    if name == "sessions.db" && (has("devin") || has(".bbhome")) {
        return Some(Format::DevinDb);
    }
    if name == "history.jsonl" {
        if has(".claude/") {
            return Some(Format::ClaudeHistory);
        }
        if has(".codex/") {
            return Some(Format::CodexHistory);
        }
    }
    if name.ends_with(".jsonl") {
        if has(".claude/projects/") {
            return Some(Format::Claude);
        }
        if name.starts_with("rollout-") {
            return Some(Format::Codex);
        }
    }
    if name == "sessions.json" && has("tcode/") {
        return Some(Format::Tcode);
    }
    if name.ends_with(".json") && has("/transcripts/") && (has("devin") || has(".bbhome")) {
        return Some(Format::Atif);
    }
    if name.contains("backup")
        && (name.ends_with(".tar.zst") || name.ends_with(".tar.gz") || name.ends_with(".tar"))
    {
        return Some(Format::Archive);
    }
    None
}

pub fn discover(roots: &[PathBuf], extra: &[Source]) -> Discovery {
    let mut result = Discovery::default();
    let mut seen = BTreeSet::new();
    for source in extra {
        if source.path.is_dir() {
            for entry in WalkDir::new(&source.path)
                .follow_links(false)
                .into_iter()
                .filter_entry(allowed)
            {
                match entry {
                    Ok(e) if e.file_type().is_file() => {
                        let name = e.file_name().to_string_lossy();
                        let accepts = match source.format {
                            Format::Claude => name.ends_with(".jsonl"),
                            Format::Codex => {
                                name.starts_with("rollout-") && name.ends_with(".jsonl")
                            }
                            Format::Atif => name.ends_with(".json"),
                            Format::DevinDb => name == "sessions.db",
                            _ => false,
                        };
                        if accepts {
                            match fs::canonicalize(e.path()) {
                                Ok(path) if seen.insert(path.clone()) => {
                                    result.sources.push(Source {
                                        path,
                                        format: source.format.clone(),
                                    })
                                }
                                Ok(_) => (),
                                Err(err) => result
                                    .warnings
                                    .push(format!("{}: {err}", e.path().display())),
                            }
                        }
                    }
                    Ok(_) => (),
                    Err(e) => result.warnings.push(e.to_string()),
                }
            }
            continue;
        }
        match fs::canonicalize(&source.path) {
            Ok(path) => {
                if seen.insert(path.clone()) {
                    result.sources.push(Source {
                        path,
                        format: source.format.clone(),
                    });
                }
            }
            Err(e) => result
                .warnings
                .push(format!("{}: {e}", source.path.display())),
        }
    }
    let (mut found, warnings) = walk_roots(roots);
    result.warnings.extend(warnings);
    // Sort before deduplicating so the format chosen for symlinked duplicates is stable.
    found.sort_by(|a, b| a.0.cmp(&b.0));
    for (entry, format) in found {
        match fs::canonicalize(&entry) {
            Ok(path) if seen.insert(path.clone()) => result.sources.push(Source { format, path }),
            Ok(_) => (),
            Err(err) => result.warnings.push(format!("{}: {err}", entry.display())),
        }
    }
    result.sources.sort_by(|a, b| a.path.cmp(&b.path));
    result
}

/// Walks the roots with a shared directory queue across threads; HOME holds hundreds of
/// thousands of entries, and listing them one directory at a time dominates `ag index`.
/// Pruning, symlink handling, and warning text match the single-threaded `WalkDir` walk.
fn walk_roots(roots: &[PathBuf]) -> (Vec<(PathBuf, Format)>, Vec<String>) {
    struct Queue {
        dirs: Vec<PathBuf>,
        busy: usize,
    }
    let mut found = vec![];
    let mut warnings = vec![];
    let mut dirs = vec![];
    for root in roots {
        match fs::symlink_metadata(root) {
            Ok(m) if m.is_dir() => dirs.push(root.clone()),
            Ok(m) if m.is_file() => found.extend(classify(root).map(|f| (root.clone(), f))),
            Ok(_) => (),
            Err(e) => warnings.push(format!("IO error for operation on {}: {e}", root.display())),
        }
    }
    let queue = Mutex::new(Queue { dirs, busy: 0 });
    let ready = Condvar::new();
    let workers = thread::available_parallelism().map_or(4, |n| n.get().min(16));
    let results = thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                scope.spawn(|| {
                    let (mut found, mut warnings) = (vec![], vec![]);
                    loop {
                        let dir = {
                            let mut q = queue.lock().unwrap();
                            loop {
                                if let Some(dir) = q.dirs.pop() {
                                    q.busy += 1;
                                    break Some(dir);
                                }
                                if q.busy == 0 {
                                    break None;
                                }
                                q = ready.wait(q).unwrap();
                            }
                        };
                        let Some(dir) = dir else {
                            ready.notify_all();
                            break;
                        };
                        let mut children = vec![];
                        match fs::read_dir(&dir) {
                            Ok(entries) => {
                                for entry in entries {
                                    let entry = match entry {
                                        Ok(e) => e,
                                        Err(e) => {
                                            warnings.push(format!(
                                                "IO error for operation on {}: {e}",
                                                dir.display()
                                            ));
                                            continue;
                                        }
                                    };
                                    let path = entry.path();
                                    match entry.file_type() {
                                        Ok(t) if t.is_dir() => {
                                            if allowed_dir(&path) {
                                                children.push(path);
                                            }
                                        }
                                        Ok(t) if t.is_file() => {
                                            found.extend(classify(&path).map(|f| (path, f)))
                                        }
                                        Ok(_) => (),
                                        Err(e) => warnings.push(format!(
                                            "IO error for operation on {}: {e}",
                                            path.display()
                                        )),
                                    }
                                }
                            }
                            Err(e) => warnings
                                .push(format!("IO error for operation on {}: {e}", dir.display())),
                        }
                        let mut q = queue.lock().unwrap();
                        q.dirs.append(&mut children);
                        q.busy -= 1;
                        drop(q);
                        ready.notify_all();
                    }
                    (found, warnings)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect::<Vec<_>>()
    });
    for (f, w) in results {
        found.extend(f);
        warnings.extend(w);
    }
    warnings.sort();
    (found, warnings)
}

/// Where Claude Code, Codex, Devin, and tcode keep conversations under HOME. Default
/// discovery walks only these, not all of HOME; use `--root` or a config for anything else.
pub fn default_roots(home: &Path) -> Vec<PathBuf> {
    [
        ".claude",
        ".codex",
        ".config/devin",
        ".local/share/claude",
        ".local/share/devin",
        ".local/share/tcode",
    ]
    .iter()
    .map(|dir| home.join(dir))
    .filter(|dir| dir.is_dir())
    .collect()
}

pub fn configured_sources() -> Vec<Source> {
    let mut sources = vec![];
    for (var, format, suffix) in [
        ("CLAUDE_CONFIG_DIR", Format::ClaudeHistory, "history.jsonl"),
        ("CODEX_HOME", Format::CodexHistory, "history.jsonl"),
    ] {
        if let Some(dir) = env::var_os(var) {
            let root = PathBuf::from(dir);
            let path = root.join(suffix);
            if path.exists() {
                sources.push(Source { format, path });
            }
            let (format, folder) = if var == "CODEX_HOME" {
                (Format::Codex, "sessions")
            } else {
                (Format::Claude, "projects")
            };
            if root.join(folder).exists() {
                sources.push(Source {
                    format,
                    path: root.join(folder),
                });
            }
            if var == "CODEX_HOME" && root.join("archived_sessions").exists() {
                sources.push(Source {
                    format: Format::Codex,
                    path: root.join("archived_sessions"),
                });
            }
        }
    }
    if let Some(data) = env::var_os("XDG_DATA_HOME") {
        let path = PathBuf::from(data).join("devin/cli/sessions.db");
        if path.exists() {
            sources.push(Source {
                format: Format::DevinDb,
                path,
            });
        }
    }
    sources
}

pub fn load_config(path: &Path) -> Result<Config> {
    serde_json::from_reader(fs::File::open(path)?)
        .with_context(|| format!("invalid source config {}", path.display()))
}
