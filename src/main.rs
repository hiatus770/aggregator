use agent_sessions::{
    discover::{self, Config},
    index,
    model::{Format, Source},
    picker,
    resume::{self, ResumeOptions},
    store::{Filter, Store},
};
use anyhow::{Context, Result, ensure};
use clap::{Args, Parser, Subcommand, ValueEnum};
use serde_json::json;
use std::{
    fs,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
};

#[derive(Parser)]
#[command(
    name = "ag",
    version,
    about = "Index, search, read, and continue local agent conversations",
    long_about = "A local CLI for Claude Code, Codex, and Devin conversations. Search returns sessions, read returns paginated entries, and resume opens an interactive agent. No service or API key is needed for indexing and search."
)]
struct Cli {
    #[arg(long, global = true, value_name = "PATH")]
    db: Option<PathBuf>,
    #[arg(long, global = true, help = "Machine-readable JSON output")]
    json: bool,
    #[arg(
        long,
        global = true,
        value_name = "PATH",
        help = "JSON config containing roots and explicit sources"
    )]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Commands,
}

#[derive(Args, Default)]
struct Inputs {
    #[arg(
        long,
        value_name = "PATH",
        help = "Search root, repeatable; defaults to HOME"
    )]
    root: Vec<PathBuf>,
    #[arg(long,value_name="FORMAT=PATH",value_parser=parse_source,help="Explicit source or source directory, repeatable")]
    source: Vec<Source>,
}

#[derive(Args, Default)]
struct Visibility {
    #[arg(long, help = "Include inactive branches (especially Devin tree nodes)")]
    all_branches: bool,
    #[arg(
        long,
        help = "Include reasoning, context, system, and developer entries"
    )]
    include_internal: bool,
}

#[derive(Args, Default)]
struct Filters {
    #[arg(long, value_enum)]
    agent: Option<Agent>,
    #[arg(long, help = "Restrict to this directory and its descendants")]
    cwd: Option<String>,
    #[arg(
        long,
        conflicts_with = "cwd",
        help = "Only sessions recorded in the current directory (excluding subdirectories)"
    )]
    local: bool,
    #[arg(long, help = "Include child and guardian sessions")]
    include_subagents: bool,
    #[command(flatten)]
    visibility: Visibility,
}

#[derive(Args)]
struct Paging {
    #[arg(long,default_value_t=1,value_parser=clap::value_parser!(u32).range(1..))]
    page: u32,
    #[arg(long,default_value_t=20,value_parser=clap::value_parser!(u32).range(1..=500))]
    page_size: u32,
}
impl Paging {
    fn offset(&self) -> usize {
        (self.page as usize - 1) * self.page_size as usize
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum Agent {
    Claude,
    Codex,
    Devin,
}
impl Agent {
    fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Devin => "devin",
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum ExportFormat {
    Markdown,
    Json,
}

#[derive(Subcommand)]
enum Commands {
    /// Find supported conversation stores; does not index them
    Discover {
        #[command(flatten)]
        inputs: Inputs,
    },
    /// Incrementally update the local full-text index
    Index {
        #[command(flatten)]
        inputs: Inputs,
        #[arg(
            long,
            help = "Hash unchanged sources too, rather than trusting size and mtime"
        )]
        verify: bool,
        #[arg(long, help = "Reparse all discovered sources")]
        force: bool,
    },
    /// Search transcripts and return one result per matching session
    Search {
        pattern: String,
        #[arg(
            long,
            conflicts_with = "fts",
            help = "Use Rust regex (scans indexed entries; supports (?i) and (?s))"
        )]
        regex: bool,
        #[arg(
            long,
            conflicts_with = "regex",
            help = "Use FTS5 query syntax instead of literal all-word search"
        )]
        fts: bool,
        #[command(flatten)]
        filters: Filters,
        #[command(flatten)]
        paging: Paging,
    },
    /// List sessions, most recently updated first
    List {
        #[command(flatten)]
        filters: Filters,
        #[command(flatten)]
        paging: Paging,
    },
    /// Read numbered transcript entries; each page includes the next command
    Read {
        session: String,
        #[command(flatten)]
        visibility: Visibility,
        #[command(flatten)]
        paging: Paging,
        #[arg(
            long,
            help = "Read a specific source variant shown in JSON read output"
        )]
        variant: Option<i64>,
    },
    /// Export an entire indexed transcript
    Export {
        session: String,
        #[arg(long, value_enum, default_value = "markdown")]
        format: ExportFormat,
        #[arg(long, help = "Create a new file; defaults to stdout")]
        output: Option<PathBuf>,
        #[command(flatten)]
        visibility: Visibility,
    },
    /// Open an interactive agent: native resume or a new session with prior context
    Resume {
        /// Session key; omit to browse recent sessions
        session: Option<String>,
        #[arg(long, help = "Only resume sessions recorded in the current directory")]
        local: bool,
        #[arg(
            long,
            value_enum,
            help = "Target agent; otherwise choose interactively (original agent in scripts)"
        )]
        agent: Option<Agent>,
        #[arg(long)]
        cwd: Option<PathBuf>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long, help = "A new follow-up instruction")]
        prompt: Option<String>,
        #[arg(
            long,
            help = "Force a new context-based session even with the original agent"
        )]
        handoff: bool,
        #[arg(long, help = "Print the launch plan without starting an agent")]
        dry_run: bool,
        #[arg(long,default_value_t=65536,value_parser=clap::value_parser!(u32).range(4096..=10485760))]
        max_bytes: u32,
    },
    /// Show indexed sources, parse warnings, and completeness
    Sources,
    /// Show index counts
    Stats,
    /// Verify SQLite, foreign keys, and full-text index integrity
    Check,
}

fn parse_source(value: &str) -> std::result::Result<Source, String> {
    let (format, path) = value.split_once('=').ok_or("expected FORMAT=PATH")?;
    if path.is_empty() {
        return Err("source path is empty".into());
    }
    let format=match format {
        "claude"=>Format::Claude,"codex"=>Format::Codex,"devin"|"devin-db"|"devin_db"=>Format::DevinDb,
        "atif"=>Format::Atif,"tcode"=>Format::Tcode,"claude-history"|"claude_history"=>Format::ClaudeHistory,
        "codex-history"|"codex_history"=>Format::CodexHistory,"archive"=>Format::Archive,
        _=>return Err("format must be claude, codex, devin-db, atif, tcode, claude-history, codex-history, or archive".into()),
    };
    Ok(Source {
        format,
        path: path.into(),
    })
}

fn filter(filters: &Filters) -> Result<Filter> {
    Ok(Filter {
        agent: filters.agent.map(|a| a.name().into()),
        cwd: if filters.local {
            Some(
                std::env::current_dir()?
                    .into_os_string()
                    .into_string()
                    .map_err(|_| anyhow::anyhow!("current directory is not valid UTF-8"))?,
            )
        } else {
            filters.cwd.clone()
        },
        cwd_exact: filters.local,
        include_subagents: filters.include_subagents,
        all_branches: filters.visibility.all_branches,
        include_internal: filters.visibility.include_internal,
        variants: None,
    })
}
fn visibility(v: &Visibility) -> Filter {
    Filter {
        all_branches: v.all_branches,
        include_internal: v.include_internal,
        ..Default::default()
    }
}

fn inputs(cli: &Cli, input: &Inputs) -> Result<discover::Discovery> {
    let config = cli
        .config
        .as_ref()
        .map(|p| discover::load_config(p))
        .transpose()?
        .unwrap_or_else(Config::default);
    let mut roots = config.roots;
    roots.extend(input.root.clone());
    let mut sources = config.sources;
    sources.extend(input.source.clone());
    if roots.is_empty() && sources.is_empty() {
        roots.extend(discover::default_roots(&discover::home()?));
        sources.extend(discover::configured_sources());
    }
    Ok(discover::discover(&roots, &sources))
}

fn write_json(value: &impl serde::Serialize) -> Result<()> {
    let out = io::stdout();
    let mut lock = out.lock();
    serde_json::to_writer_pretty(&mut lock, value)?;
    writeln!(lock)?;
    Ok(())
}
fn safe(value: &str) -> String {
    value
        .chars()
        .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')
        .collect()
}
fn base(cli: &Cli, db: &Path) -> String {
    format!(
        "ag --db {}{}",
        resume::shell_quote(&db.to_string_lossy()),
        if cli.json { " --json" } else { "" }
    )
}
fn page_command(base: &str, command: &str, paging: &Paging) -> String {
    format!(
        "{base} {command} --page {} --page-size {}",
        paging.page + 1,
        paging.page_size
    )
}
fn filter_flags(f: &Filters) -> String {
    let mut s = visibility_flags(&f.visibility);
    if let Some(a) = f.agent {
        s.push_str(&format!(" --agent {}", a.name()));
    }
    if let Some(cwd) = &f.cwd {
        s.push_str(&format!(" --cwd {}", resume::shell_quote(cwd)));
    }
    if f.local {
        s.push_str(" --local");
    }
    if f.include_subagents {
        s.push_str(" --include-subagents");
    }
    s
}
fn visibility_flags(v: &Visibility) -> String {
    format!(
        "{}{}",
        if v.all_branches {
            " --all-branches"
        } else {
            ""
        },
        if v.include_internal {
            " --include-internal"
        } else {
            ""
        }
    )
}

fn run(cli: &Cli) -> Result<i32> {
    if let Commands::Discover { inputs: input } = &cli.command {
        let found = inputs(cli, input)?;
        if cli.json {
            write_json(
                &json!({"schema_version":1,"sources":found.sources,"warnings":found.warnings}),
            )?;
        } else {
            for s in found.sources {
                println!(
                    "{}\t{}",
                    serde_json::to_string(&s.format)?.trim_matches('"'),
                    safe(&s.path.to_string_lossy())
                );
            }
            for w in found.warnings {
                eprintln!("warning: {}", safe(&w));
            }
        }
        return Ok(0);
    }
    let db = cli.db.clone().map(Ok).unwrap_or_else(index::default_db)?;
    if !matches!(cli.command, Commands::Index { .. }) {
        ensure!(
            db.is_file(),
            "No index exists at {}. Run `ag index` first, or use `--db PATH` to select an existing index.",
            db.display()
        );
    }
    // Canonicalize after creation so continuation packets contain an absolute index path.
    let mut store = Store::open(&db)?;
    let db = fs::canonicalize(&db)?;
    match &cli.command {
        Commands::Index {
            inputs: input,
            verify,
            force,
        } => {
            let found = inputs(cli, input)?;
            index::reject_source_as_index(&db, &found.sources)?;
            let mut report = index::index(&mut store, &found.sources, *verify, *force);
            report.warnings.extend(found.warnings);
            if cli.json {
                write_json(&json!({"schema_version":1,"report":report,"stats":store.stats()?}))?;
            } else {
                println!(
                    "{} indexed, {} unchanged, {} failed; {} session variants, {} entries imported",
                    report.indexed,
                    report.unchanged,
                    report.failed,
                    report.sessions_imported,
                    report.messages_imported
                );
                for w in &report.warnings {
                    eprintln!("warning: {}", safe(w));
                }
            }
            return Ok(if report.failed > 0 { 1 } else { 0 });
        }
        Commands::Search {
            pattern,
            regex,
            fts,
            filters,
            paging,
        } => {
            let count: i64 =
                store
                    .conn
                    .query_row("SELECT count(*) FROM current_sessions", [], |r| r.get(0))?;
            ensure!(
                count > 0,
                "The index at {} is empty. Run `ag index` first, or use `--db PATH` to select your populated index.",
                db.display()
            );
            let offset = paging.offset();
            let (total, sessions) = store.search_sessions_page(
                pattern,
                *regex,
                *fts,
                &filter(filters)?,
                offset,
                paging.page_size as usize,
            )?;
            let more = offset.saturating_add(sessions.len()) < total;
            let command = format!(
                "search {}{}{}{}",
                resume::shell_quote(pattern),
                if *regex { " --regex" } else { "" },
                if *fts { " --fts" } else { "" },
                filter_flags(filters)
            );
            let next = more.then(|| page_command(&base(cli, &db), &command, paging));
            let read_commands = sessions
                .iter()
                .map(|hit| -> Result<String> {
                    let position =
                        store.read_offset_for(&hit.session.key, hit.ordinal, &filter(filters)?)?;
                    Ok(format!(
                        "{} read {}{} --page {} --page-size {}",
                        base(cli, &db),
                        resume::shell_quote(&hit.session.key),
                        visibility_flags(&filters.visibility),
                        position / paging.page_size as usize + 1,
                        paging.page_size
                    ))
                })
                .collect::<Result<Vec<_>>>()?;
            if cli.json {
                let mut session_json = Vec::new();
                for (hit, read_command) in sessions.iter().zip(&read_commands) {
                    let mut value = serde_json::to_value(hit)?;
                    value["read_command"] = json!(read_command);
                    session_json.push(value);
                }
                write_json(
                    &json!({"schema_version":1,"database":db,"pattern":pattern,"mode":if *regex{"regex"}else if *fts{"fts"}else{"words"},"page":paging.page,"page_size":paging.page_size,"total_sessions":total,"has_more":more,"next_command":next,"sessions":session_json}),
                )?;
            } else {
                println!(
                    "{} sessions · page {} · showing {}",
                    total,
                    paging.page,
                    sessions.len()
                );
                for (hit, read_command) in sessions.iter().zip(&read_commands) {
                    println!(
                        "\n{}  {}  ({} matching entries{})\n  {}\n  Read: {}",
                        hit.session.key,
                        safe(&hit.session.title),
                        hit.matches,
                        if hit.session.history_only {
                            ", prompt history only"
                        } else {
                            ""
                        },
                        safe(&hit.snippet).replace('\n', " "),
                        read_command
                    );
                }
                if let Some(next) = next {
                    println!("\nNext: {next}");
                }
            }
        }
        Commands::List { filters, paging } => {
            let sessions = store.list(
                &filter(filters)?,
                paging.page_size as usize + 1,
                paging.offset(),
            )?;
            let more = sessions.len() > paging.page_size as usize;
            let sessions = &sessions[..sessions.len().min(paging.page_size as usize)];
            let next = more.then(|| {
                page_command(
                    &base(cli, &db),
                    &format!("list{}", filter_flags(filters)),
                    paging,
                )
            });
            if cli.json {
                write_json(
                    &json!({"schema_version":1,"page":paging.page,"page_size":paging.page_size,"has_more":more,"next_command":next,"sessions":sessions}),
                )?;
            } else {
                for s in sessions {
                    println!(
                        "{}\t{}\t{}{}",
                        s.key,
                        s.updated_at.as_deref().unwrap_or("unknown"),
                        safe(&s.title),
                        if s.history_only {
                            " [prompt history only]"
                        } else {
                            ""
                        }
                    );
                }
                if let Some(next) = next {
                    println!("\nNext: {next}");
                }
            }
        }
        Commands::Read {
            session,
            visibility: v,
            paging,
            variant,
        } => {
            let t = store.read(
                session,
                &visibility(v),
                paging.page_size as usize,
                paging.offset(),
                *variant,
            )?;
            let command = format!(
                "read {}{}{}",
                resume::shell_quote(&t.session.key),
                visibility_flags(v),
                variant
                    .map(|id| format!(" --variant {id}"))
                    .unwrap_or_default()
            );
            let next = t
                .has_more
                .then(|| page_command(&base(cli, &db), &command, paging));
            if cli.json {
                write_json(
                    &json!({"schema_version":1,"page":paging.page,"page_size":paging.page_size,"next_command":next,"transcript":t}),
                )?;
            } else {
                println!(
                    "{} · {}\nSource: {}\nPage {} · {} entries total{}",
                    t.session.key,
                    safe(&t.session.title),
                    safe(&t.session.origin),
                    paging.page,
                    t.total_entries,
                    if t.session.history_only {
                        " · PROMPT HISTORY ONLY"
                    } else {
                        ""
                    }
                );
                for (i, m) in t.messages.iter().enumerate() {
                    println!(
                        "\n[{}] {} · {} · {} · chars {}..{} of {}\n{}",
                        paging.offset() + i + 1,
                        m.role,
                        m.kind,
                        m.locator,
                        m.text_offset,
                        m.text_offset + m.text.chars().count(),
                        m.total_text_chars,
                        safe(&m.text)
                    );
                }
                if let Some(next) = next {
                    println!("\nNext: {next}");
                } else {
                    println!("\nEnd of transcript.");
                }
            }
        }
        Commands::Export {
            session,
            format,
            output,
            visibility: v,
        } => {
            let t = store.read(session, &visibility(v), 1_000_000, 0, None)?;
            ensure!(!t.has_more, "transcript exceeds export entry limit");
            let body = match format {
                ExportFormat::Markdown => resume::markdown(&t),
                ExportFormat::Json => {
                    serde_json::to_string_pretty(&json!({"schema_version":1,"transcript":t}))?
                }
            };
            if let Some(path) = output {
                let mut opts = fs::OpenOptions::new();
                opts.create_new(true).write(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    opts.mode(0o600);
                }
                opts.open(path)
                    .with_context(|| {
                        format!(
                            "cannot create {} (existing files are not overwritten)",
                            path.display()
                        )
                    })?
                    .write_all(body.as_bytes())?;
                if cli.json {
                    write_json(&json!({"schema_version":1,"output":path}))?;
                } else {
                    println!("{}", path.display());
                }
            } else {
                io::stdout().lock().write_all(body.as_bytes())?;
            }
        }
        Commands::Resume {
            session,
            local,
            agent,
            cwd,
            model,
            prompt,
            handoff,
            dry_run,
            max_bytes,
        } => {
            ensure!(
                !cli.json || *dry_run,
                "use --dry-run with --json to inspect a launch plan"
            );
            ensure!(
                !cli.json || session.is_some(),
                "JSON resume requires a session key; use ag list --json to browse sessions"
            );
            let session_filter = filter(&Filters {
                local: *local,
                ..Default::default()
            })?;
            let interactive = io::stdin().is_terminal();
            // Full keyboard control (arrows, live-filter typing) needs a real terminal on both
            // ends; piped stdin/stdout (scripts, tests) keep the numbered line-based fallback.
            let tty_ui = interactive && io::stdout().is_terminal() && !cli.json;
            let choosing_session = session.is_none();
            // The agent chooser follows the browser; one screen guard across both avoids
            // flashing the main screen between them.
            let screen = (tty_ui && agent.is_none())
                .then(picker::TtyGuard::new)
                .transpose()?;
            let browse = |query: Option<&str>| -> Result<Option<_>> {
                if tty_ui {
                    // Refresh the index while the browser is open; it reloads when done, so
                    // sessions from since the last `ag index` appear without waiting for it.
                    let found = inputs(cli, &Inputs::default())?;
                    index::reject_source_as_index(&db, &found.sources)?;
                    let (done, refresh) = std::sync::mpsc::channel();
                    let db = db.clone();
                    std::thread::spawn(move || {
                        if let Ok(mut store) = Store::open(&db) {
                            index::index(&mut store, &found.sources, false, false);
                        }
                        let _ = done.send(());
                    });
                    picker::browse_tty_filtered(&store, query, &session_filter, Some(refresh))
                } else {
                    picker::browse_filtered(
                        &store,
                        query,
                        &session_filter,
                        &mut io::stdin().lock(),
                        &mut io::stderr().lock(),
                    )
                }
            };
            let selected = match session {
                Some(id) => match store.resolve(id) {
                    Ok(selected) => selected,
                    Err(_) if interactive && !cli.json => {
                        let Some(selected) = browse(Some(id))? else {
                            return Ok(0);
                        };
                        selected
                    }
                    Err(e) => return Err(e),
                },
                None => {
                    let Some(selected) = browse(None)? else {
                        return Ok(0);
                    };
                    selected
                }
            };
            ensure!(
                !*local || selected.cwd == session_filter.cwd,
                "session {} was not recorded in the current directory",
                selected.key
            );
            let target = if let Some(agent) = agent {
                agent.name().to_owned()
            } else if !cli.json && (choosing_session || interactive) {
                let found = if tty_ui {
                    picker::provider_tty(&selected)?
                } else {
                    picker::provider(&selected, &mut io::stdin().lock(), &mut io::stderr().lock())?
                };
                let Some(target) = found else {
                    return Ok(0);
                };
                target
            } else {
                selected.agent.clone()
            };
            drop(screen);
            let plan = resume::plan(
                &store,
                &db,
                &selected.key,
                ResumeOptions {
                    agent: Some(&target),
                    cwd: cwd.as_deref(),
                    model: model.as_deref(),
                    prompt: prompt.as_deref(),
                    force_handoff: *handoff,
                    max_bytes: *max_bytes as usize,
                },
            )?;
            if *dry_run {
                if cli.json {
                    write_json(&json!({"schema_version":1,"plan":plan}))?;
                } else {
                    println!(
                        "{}: {}\nDirectory: {}",
                        plan.mode,
                        plan.note,
                        plan.command.cwd.display()
                    );
                    for (k, v) in &plan.command.env {
                        print!("{k}={} ", resume::shell_quote(v));
                    }
                    println!(
                        "{} {}",
                        plan.command.program,
                        plan.command
                            .args
                            .iter()
                            .map(|a| resume::shell_quote(a))
                            .collect::<Vec<_>>()
                            .join(" ")
                    );
                    if let Some(path) = plan.context_file {
                        println!(
                            "Context: {}{}",
                            path.display(),
                            if plan.truncated {
                                " (shortened; full transcript stays in index)"
                            } else {
                                ""
                            }
                        );
                    }
                }
            } else {
                eprintln!("{}: {}", plan.mode, plan.note);
                return resume::execute(&plan);
            }
        }
        Commands::Sources => {
            let sources = store.sources()?;
            if cli.json {
                write_json(&json!({"schema_version":1,"sources":sources}))?;
            } else {
                for s in sources {
                    println!(
                        "{}\t{}\tcomplete={}\twarnings={}",
                        s["id"],
                        s["path"].as_str().unwrap_or(""),
                        s["complete"],
                        s["warnings"].as_array().map(Vec::len).unwrap_or(0)
                    );
                }
            }
        }
        Commands::Stats => {
            let mut stats = store.stats()?;
            stats["database"] = json!(db);
            write_json(&stats)?;
        }
        Commands::Check => {
            store.check()?;
            if cli.json {
                write_json(&json!({"schema_version":1,"ok":true}))?;
            } else {
                println!("SQLite, foreign keys, and FTS index: ok");
            }
        }
        Commands::Discover { .. } => unreachable!(),
    }
    Ok(0)
}

fn main() {
    let cli = Cli::parse();
    match run(&cli) {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            if let Some(io) = e.downcast_ref::<io::Error>()
                && io.kind() == io::ErrorKind::BrokenPipe
            {
                return;
            }
            if cli.json {
                eprintln!("{}", json!({"schema_version":1,"error":format!("{e:#}")}));
            } else {
                eprintln!("error: {e:#}");
            }
            std::process::exit(1);
        }
    }
}
