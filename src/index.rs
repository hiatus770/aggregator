use crate::{
    model::{Format, Source},
    parse,
    store::Store,
};
use anyhow::Result;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{BufReader, Read},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::UNIX_EPOCH,
};

#[derive(Debug, Default, Serialize)]
pub struct IndexReport {
    pub indexed: usize,
    pub unchanged: usize,
    pub failed: usize,
    pub incomplete_sources: usize,
    pub sessions_imported: usize,
    pub messages_imported: usize,
    pub ignored_records: u64,
    pub warnings: Vec<String>,
}

fn relevant_files(source: &Source) -> Result<Vec<PathBuf>> {
    let mut paths = vec![source.path.clone()];
    if source.format == Format::DevinDb {
        let wal = PathBuf::from(format!("{}-wal", source.path.display()));
        if wal.exists() {
            paths.push(wal);
        }
    }
    if source.format == Format::Tcode {
        let root = parse::bounded_json(File::open(&source.path)?)?;
        if let Some(sessions) = root["sessions"].as_array() {
            for session in sessions {
                if let Some(id) = session["id"]
                    .as_str()
                    .filter(|id| id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
                {
                    let p = source.path.with_file_name(format!("{id}.jsonl"));
                    if p.exists() {
                        paths.push(p);
                    }
                }
            }
        }
    }
    Ok(paths)
}

pub fn stamp(source: &Source) -> Result<String> {
    // Bump the parser revision when interpretation changes without a package version bump.
    let mut parts = vec![format!("parser:{}:3", env!("CARGO_PKG_VERSION"))];
    for path in relevant_files(source)? {
        let m = fs::metadata(&path)?;
        parts.push(format!(
            "{}:{}:{}",
            path.display(),
            m.len(),
            m.modified()?.duration_since(UNIX_EPOCH)?.as_nanos()
        ));
    }
    Ok(parts.join("|"))
}

pub fn digest(source: &Source) -> Result<String> {
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 128 * 1024];
    for path in relevant_files(source)? {
        hash.update(path.as_os_str().as_encoded_bytes());
        hash.update([0]);
        let mut reader = BufReader::new(File::open(path)?);
        loop {
            let n = reader.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            hash.update(&buffer[..n]);
        }
    }
    Ok(format!("{:x}", hash.finalize()))
}

/// What a worker hands the writer for one source.
enum Prepared {
    Unchanged,
    Changed {
        stamp: String,
        digest: String,
        parsed: crate::model::Parsed,
    },
}

/// Fingerprint, hash, and parse one source. Runs on worker threads; touches no database.
fn prepare(
    source: &Source,
    cached: Option<&(String, String, bool)>,
    verify: bool,
    force: bool,
) -> Result<Prepared> {
    let before = stamp(source)?;
    if !force && !verify && cached.is_some_and(|(s, _, complete)| *complete && s == &before) {
        return Ok(Prepared::Unchanged);
    }
    let hash = digest(source)?;
    if !force && cached.is_some_and(|(s, d, complete)| *complete && s == &before && d == &hash) {
        return Ok(Prepared::Unchanged);
    }
    let mut parsed = parse::parse(source)?;
    let after = stamp(source)?;
    if before != after {
        parsed.incomplete = true;
        parsed
            .warnings
            .push("source changed during import; saved snapshot will be retried".into());
    }
    if parsed.incomplete && parsed.warnings.is_empty() {
        parsed
            .warnings
            .push("incomplete final record; source will be retried".into());
    }
    Ok(Prepared::Changed {
        stamp: before,
        digest: hash,
        parsed,
    })
}

/// Sources are hashed and parsed in parallel, largest first so a big archive or Devin
/// database doesn't start last; this thread alone writes, one transaction per source.
/// Warnings are reported in source order regardless of completion order.
pub fn index(store: &mut Store, sources: &[Source], verify: bool, force: bool) -> IndexReport {
    let mut report = IndexReport::default();
    let cache = match store.cached_all() {
        Ok(cache) => cache,
        Err(e) => {
            report.failed = sources.len();
            report.warnings.push(format!("reading index state: {e:#}"));
            return report;
        }
    };
    let mut order: Vec<usize> = (0..sources.len()).collect();
    order.sort_by_cached_key(|&i| {
        std::cmp::Reverse(fs::metadata(&sources[i].path).map_or(0, |m| m.len()))
    });
    let workers = thread::available_parallelism()
        .map_or(4, |n| n.get())
        .min(8)
        .min(sources.len())
        .max(1);
    let next = AtomicUsize::new(0);
    let mut warnings: Vec<Vec<String>> = vec![vec![]; sources.len()];
    // A small bound keeps at most a few parsed sources in memory while the writer catches up.
    let (tx, rx) = mpsc::sync_channel::<(usize, Result<Prepared>)>(workers);
    thread::scope(|scope| {
        for _ in 0..workers {
            let (tx, next, order, cache) = (tx.clone(), &next, &order, &cache);
            scope.spawn(move || {
                while let Some(&i) = order.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let source = &sources[i];
                    let cached = source.path.to_str().and_then(|p| cache.get(p));
                    if tx
                        .send((i, prepare(source, cached, verify, force)))
                        .is_err()
                    {
                        break;
                    }
                }
            });
        }
        drop(tx);
        for (i, prepared) in rx {
            let source = &sources[i];
            let outcome = prepared.and_then(|prepared| {
                let Prepared::Changed {
                    stamp,
                    digest,
                    parsed,
                } = prepared
                else {
                    report.unchanged += 1;
                    return Ok(());
                };
                store.replace(source, &stamp, &digest, &parsed)?;
                report.indexed += 1;
                report.incomplete_sources += usize::from(parsed.incomplete);
                report.sessions_imported += parsed.sessions.len();
                report.messages_imported += parsed
                    .sessions
                    .iter()
                    .map(|s| s.messages.len())
                    .sum::<usize>();
                report.ignored_records += parsed.ignored_records;
                warnings[i].extend(
                    parsed
                        .warnings
                        .into_iter()
                        .map(|w| format!("{}: {w}", source.path.display())),
                );
                Ok(())
            });
            if let Err(e) = outcome {
                report.failed += 1;
                warnings[i].push(format!("{}: {e:#}", source.path.display()));
            }
        }
    });
    report.warnings = warnings.into_iter().flatten().collect();
    report
}

pub fn default_db() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("AG_DB") {
        return Ok(PathBuf::from(path));
    }
    if let Some(path) = checkout_index(&std::env::current_exe()?) {
        return Ok(path);
    }
    let root = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or(crate::discover::home()?.join(".local/share"));
    Ok(root.join("agent-sessions/index.sqlite"))
}

/// A checkout build and its launcher must select the same populated index.
/// Installed binaries keep the normal user-data default; selection never depends on cwd.
pub fn checkout_index(executable: &Path) -> Option<PathBuf> {
    let profile = executable.parent()?;
    if !matches!(profile.file_name()?.to_str()?, "debug" | "release") {
        return None;
    }
    let target = profile.parent()?;
    if target.file_name()? != "target" {
        return None;
    }
    let root = target.parent()?;
    let index = root.join(".local/index.sqlite");
    (root.join("Cargo.toml").is_file() && index.is_file()).then_some(index)
}

pub fn reject_source_as_index(db: &Path, sources: &[Source]) -> Result<()> {
    let db = fs::canonicalize(db).unwrap_or_else(|_| db.to_path_buf());
    anyhow::ensure!(
        !sources
            .iter()
            .any(|s| fs::canonicalize(&s.path).unwrap_or_else(|_| s.path.clone()) == db),
        "index path is also a source; choose a separate --db"
    );
    Ok(())
}
