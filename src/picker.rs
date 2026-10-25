use crate::store::{Filter, SessionInfo, Store};
use anyhow::{Context, Result, ensure};
use crossterm::{
    cursor::{self, Hide, Show},
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    execute, queue,
    style::{Attribute, Color, Print, ResetColor, SetAttribute, SetForegroundColor},
    terminal::{
        self, BeginSynchronizedUpdate, Clear, ClearType, EndSynchronizedUpdate,
        EnterAlternateScreen, LeaveAlternateScreen,
    },
};
use std::{
    collections::{HashMap, HashSet},
    io::{self, BufRead, Write},
    path::Path,
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};
use unicode_width::UnicodeWidthChar;

const PAGE_SIZE: usize = 10;
const PREVIEW_SIZE: usize = 5;

fn label(text: &str, max: usize) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(max)
        .collect()
}

/// Truncates to `cols` terminal cells; wide characters would otherwise wrap a row and
/// push the whole frame down a line.
fn fit(text: &str, cols: usize) -> String {
    let mut used = 0;
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take_while(|c| {
            used += c.width().unwrap_or(0);
            used <= cols
        })
        .collect()
}

fn cells(text: &str) -> usize {
    text.chars().map(|c| c.width().unwrap_or(0)).sum()
}

fn preview_text(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')
        .collect()
}

fn input(
    reader: &mut impl BufRead,
    writer: &mut impl Write,
    prompt: &str,
) -> Result<Option<String>> {
    write!(writer, "{prompt}")?;
    writer.flush()?;
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    Ok(Some(line.trim().to_owned()))
}

fn matching(store: &Store, query: &str, filter: &Filter) -> Result<Vec<SessionInfo>> {
    // Keep recent order rather than relevance order in the browser.
    let recent = store.list(filter, 100_001, 0)?;
    ensure!(
        recent.len() <= 100_000,
        "too many sessions for the interactive browser; use ag search with filters"
    );
    if query.is_empty() {
        return Ok(recent);
    }
    let pattern = format!("(?i:{query})");
    let regex = regex::RegexBuilder::new(&pattern)
        .size_limit(10 * 1024 * 1024)
        .build()
        .context("invalid search regex")?;
    let keys: HashSet<_> = store
        .search_sessions(&pattern, true, false, filter)?
        .into_iter()
        .map(|hit| hit.session.key)
        .collect();
    Ok(recent
        .into_iter()
        .filter(|s| {
            keys.contains(&s.key)
                || regex.is_match(&s.title)
                || regex.is_match(&s.key)
                || s.cwd.as_ref().is_some_and(|cwd| regex.is_match(cwd))
        })
        .collect())
}

/// Subsequence match of `needle` in `haystack` (case-insensitive, fzf-style): every needle
/// character must appear in order, not necessarily contiguously. Returns `None` when some
/// needle character is missing or the match is too scattered to be meaningful (more separate
/// runs than `max(3, len/2)`, as when a long word happens to be spelled across a UUID and a
/// path); otherwise a score where higher ranks better — rewarding matches that start at a
/// word/path boundary and runs of consecutive characters, with a mild preference for shorter
/// haystacks so a tight match beats a loose one in a long string. Every starting position is
/// tried, so a tight match later in the haystack beats a loose one at its start.
fn fuzzy_score(haystack: &str, needle: &str) -> Option<i32> {
    if needle.is_empty() {
        return Some(0);
    }
    let hay: Vec<char> = haystack.chars().collect();
    let hay_lower: Vec<char> = hay.iter().map(|c| c.to_ascii_lowercase()).collect();
    let needle_lower: Vec<char> = needle.chars().map(|c| c.to_ascii_lowercase()).collect();
    let max_runs = (needle_lower.len() / 2).max(3);
    let attempt = |start: usize| -> Option<i32> {
        let mut score = 0i32;
        let mut runs = 0usize;
        let mut hay_idx = start;
        let mut prev_match: Option<usize> = None;
        for &nc in &needle_lower {
            let j = hay_idx + hay_lower[hay_idx..].iter().position(|&c| c == nc)?;
            if j == 0 || matches!(hay[j - 1], ' ' | '/' | '-' | '_' | ':' | '.') {
                score += 8;
            }
            if prev_match.is_some() && prev_match == j.checked_sub(1) {
                score += 6;
            } else {
                runs += 1;
            }
            score += 1;
            prev_match = Some(j);
            hay_idx = j + 1;
        }
        (runs <= max_runs).then_some(score)
    };
    let best = (0..hay_lower.len())
        .filter(|&i| hay_lower[i] == needle_lower[0])
        .filter_map(attempt)
        .max()?;
    Some(best - (hay.len() as i32 - needle_lower.len() as i32).max(0) / 20)
}

/// Live, type-to-filter matching for the keyboard browser: fuzzy-ranks sessions by title, key,
/// agent, and directory, and still folds in sessions whose transcript content literally
/// contains the query (unranked, like the line-based browser's `/REGEX` content search) so
/// typing never misses a session purely because the match is in the transcript body.
/// Where and why a session matched the query in its transcript content, so the browser can
/// show the match without the user opening a preview, and jump straight to it if they do.
#[derive(Clone)]
struct ContentHit {
    ordinal: i64,
    snippet: String,
    variant_id: i64,
}

/// `previous` is the last query and its content hits: when the new query only extends it,
/// matches can only shrink, so the transcript scan is limited to those sessions.
#[cfg(test)]
fn fuzzy_matching(
    store: &Store,
    query: &str,
    previous: Option<(&str, &HashMap<String, ContentHit>)>,
) -> Result<(Vec<SessionInfo>, HashMap<String, ContentHit>)> {
    let recent = recent_sessions(store)?;
    let content = content_hits(store, query, previous)?;
    Ok((rank(&recent, query, &content), content))
}

#[cfg(test)]
fn recent_sessions(store: &Store) -> Result<Vec<SessionInfo>> {
    let recent = store.list(&Filter::default(), 100_001, 0)?;
    ensure!(
        recent.len() <= 100_000,
        "too many sessions for the interactive browser; use ag search with filters"
    );
    Ok(recent)
}

/// Sessions whose transcript contains `query` literally, case-insensitively.
fn content_hits(
    store: &Store,
    query: &str,
    previous: Option<(&str, &HashMap<String, ContentHit>)>,
) -> Result<HashMap<String, ContentHit>> {
    if query.is_empty() {
        return Ok(HashMap::new());
    }
    let literal = format!("(?i:{})", regex::escape(query));
    let narrowed = previous
        .filter(|(prev, _)| !prev.is_empty() && query.len() > prev.len() && query.starts_with(prev))
        .map(|(_, hits)| hits.values().map(|h| h.variant_id).collect());
    let filter = Filter {
        variants: narrowed,
        ..Default::default()
    };
    Ok(store
        .search_sessions(&literal, true, false, &filter)?
        .into_iter()
        .map(|hit| {
            (
                hit.session.key,
                ContentHit {
                    ordinal: hit.ordinal,
                    snippet: hit.snippet,
                    variant_id: hit.session.variant_id,
                },
            )
        })
        .collect())
}

/// Ranks in tiers, newest first within ties: the query appearing literally in the title,
/// key, agent, or directory; then literally in the transcript; then fuzzy-only matches.
/// Fuzzy matches never outrank an exact one, however their scores compare.
fn rank(
    recent: &[SessionInfo],
    query: &str,
    content: &HashMap<String, ContentHit>,
) -> Vec<SessionInfo> {
    if query.is_empty() {
        return recent.to_vec();
    }
    let needle = query.to_lowercase();
    let mut scored: Vec<(u8, i32, &SessionInfo)> = recent
        .iter()
        .filter_map(|s| {
            let line = format!(
                "{} {} {} {}",
                s.agent,
                s.title,
                s.key,
                s.cwd.as_deref().unwrap_or("")
            );
            let fuzzy = fuzzy_score(&line, query);
            if line.to_lowercase().contains(&needle) {
                Some((0, fuzzy.unwrap_or(0), s))
            } else if content.contains_key(&s.key) {
                Some((1, 0, s))
            } else {
                fuzzy.map(|score| (2, score, s))
            }
        })
        .collect();
    // Stable, so `recent` order (newest first) breaks ties.
    scored.sort_by_key(|&(tier, score, _)| (tier, std::cmp::Reverse(score)));
    scored.into_iter().map(|(_, _, s)| s.clone()).collect()
}

type SearchResult = Result<HashMap<String, ContentHit>, String>;

/// Transcript search on its own connection and thread, so typing never waits for a scan.
/// A new query interrupts the scan in progress; only the newest query's result is sent.
struct ContentSearch {
    jobs: Option<mpsc::Sender<(String, bool)>>,
    results: mpsc::Receiver<(String, SearchResult)>,
    interrupt: rusqlite::InterruptHandle,
}

impl ContentSearch {
    fn start(store: &Store, seed: &str, hits: HashMap<String, ContentHit>) -> Result<Self> {
        let path = store
            .conn
            .path()
            .filter(|p| !p.is_empty())
            .context("interactive search needs a file-backed index")?;
        let worker = Store::open(Path::new(path))?;
        let interrupt = worker.conn.get_interrupt_handle();
        // Each job is a query and whether the index changed, which voids the narrowing.
        let (jobs, inbox) = mpsc::channel::<(String, bool)>();
        let (outbox, results) = mpsc::channel();
        let mut previous = (seed.to_owned(), hits);
        thread::spawn(move || {
            while let Ok((mut query, mut reset)) = inbox.recv() {
                loop {
                    // Skip to the newest query typed while waiting.
                    while let Ok((newer, newer_reset)) = inbox.try_recv() {
                        query = newer;
                        reset |= newer_reset;
                    }
                    if reset {
                        previous = (String::new(), HashMap::new());
                        reset = false;
                    }
                    let found = content_hits(&worker, &query, Some((&previous.0, &previous.1)));
                    match found {
                        Ok(hits) => {
                            previous = (query.clone(), hits.clone());
                            if outbox.send((query, Ok(hits))).is_err() {
                                return;
                            }
                        }
                        // Interrupted for a newer query, or by a stray interrupt: run again.
                        Err(e) if is_interrupt(&e) => continue,
                        Err(e) => {
                            if outbox.send((query, Err(e.to_string()))).is_err() {
                                return;
                            }
                        }
                    }
                    break;
                }
            }
        });
        Ok(Self {
            jobs: Some(jobs),
            results,
            interrupt,
        })
    }

    fn search(&self, query: &str) {
        self.send(query, false);
    }

    /// Search again from scratch after the index changed underneath the worker.
    fn research(&self, query: &str) {
        self.send(query, true);
    }

    fn send(&self, query: &str, reset: bool) {
        if let Some(jobs) = &self.jobs {
            let _ = jobs.send((query.to_owned(), reset));
        }
        self.interrupt.interrupt();
    }
}

impl Drop for ContentSearch {
    fn drop(&mut self) {
        self.jobs = None;
        self.interrupt.interrupt();
    }
}

fn is_interrupt(e: &anyhow::Error) -> bool {
    e.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<rusqlite::Error>(),
            Some(rusqlite::Error::SqliteFailure(f, _)) if f.code == rusqlite::ErrorCode::OperationInterrupted
        )
    })
}

enum Preview {
    Back,
    Resume,
    Cancel,
}

fn preview(
    store: &Store,
    session: &SessionInfo,
    reader: &mut impl BufRead,
    writer: &mut impl Write,
) -> Result<Preview> {
    let mut page = 0;
    loop {
        let transcript = store.read(
            &session.key,
            &Filter::default(),
            PREVIEW_SIZE,
            page * PREVIEW_SIZE,
            None,
        )?;
        writeln!(
            writer,
            "\n{}\n{}\nDirectory: {}\nSource: {}{}\nTranscript page {}\n",
            label(&session.title, 120),
            session.key,
            label(session.cwd.as_deref().unwrap_or("unknown"), 160),
            label(&session.origin, 200),
            if session.history_only {
                "\nPROMPT HISTORY ONLY: assistant replies are unavailable."
            } else {
                ""
            },
            page + 1
        )?;
        for (i, m) in transcript.messages.iter().enumerate() {
            writeln!(
                writer,
                "[{}] {} / {} · chars {}..{} of {}\n{}\n",
                page * PREVIEW_SIZE + i + 1,
                m.role,
                m.kind,
                m.text_offset,
                m.text_offset + m.text.chars().count(),
                m.total_text_chars,
                preview_text(&m.text)
            )?;
        }
        if transcript.messages.is_empty() {
            writeln!(writer, "No readable entries on this branch.")?;
        }
        let Some(choice) = input(
            reader,
            writer,
            "r resume · n next page · p previous page · b back · q quit > ",
        )?
        else {
            return Ok(Preview::Cancel);
        };
        match choice.as_str() {
            "r" | "resume" => return Ok(Preview::Resume),
            "b" | "back" => return Ok(Preview::Back),
            "q" | "quit" => return Ok(Preview::Cancel),
            "n" if transcript.has_more => page += 1,
            "p" if page > 0 => page -= 1,
            "n" => writeln!(writer, "End of transcript.")?,
            "p" => writeln!(writer, "Already on the first page.")?,
            _ => writeln!(writer, "Choose r, n, p, b, or q.")?,
        }
    }
}

/// Numbered, line-based UI works without raw terminal mode and can be exercised with scripted I/O.
/// Prompts go to the supplied writer (stderr in the CLI), leaving stdout available for JSON.
pub fn browse(
    store: &Store,
    initial_query: Option<&str>,
    reader: &mut impl BufRead,
    writer: &mut impl Write,
) -> Result<Option<SessionInfo>> {
    browse_filtered(store, initial_query, &Filter::default(), reader, writer)
}

pub fn browse_filtered(
    store: &Store,
    initial_query: Option<&str>,
    filter: &Filter,
    reader: &mut impl BufRead,
    writer: &mut impl Write,
) -> Result<Option<SessionInfo>> {
    let mut query = initial_query.unwrap_or("").to_owned();
    let mut sessions = matching(store, &query, filter)?;
    ensure!(
        !sessions.is_empty() || !query.is_empty(),
        "{}",
        if filter.cwd.is_some() {
            "no recent sessions match the current directory; run ag index if sessions are missing"
        } else {
            "no recent sessions are indexed; run ag index first"
        }
    );
    let mut page = 0;
    loop {
        let start = page * PAGE_SIZE;
        let end = (start + PAGE_SIZE).min(sessions.len());
        let rows = &sessions[start.min(sessions.len())..end];
        writeln!(
            writer,
            "\nRecent sessions · page {} · {} matching sessions{}",
            page + 1,
            sessions.len(),
            if query.is_empty() {
                String::new()
            } else {
                format!(" · filter: {}", label(&query, 80))
            }
        )?;
        for (i, s) in rows.iter().enumerate() {
            writeln!(
                writer,
                "\n {:>2}) [{}] {}{}\n     {} · {}\n     {}",
                i + 1,
                s.agent,
                label(&s.title, 100),
                if s.history_only {
                    " [prompt history only]"
                } else {
                    ""
                },
                s.updated_at.as_deref().unwrap_or("unknown date"),
                s.key,
                label(s.cwd.as_deref().unwrap_or("unknown directory"), 130)
            )?;
        }
        if rows.is_empty() {
            writeln!(
                writer,
                "No matches. Use / to clear the filter or /PATTERN to search again."
            )?;
        }
        let Some(choice) = input(
            reader,
            writer,
            "\nNumber to resume · v NUMBER preview · n/p pages · /REGEX search · q quit > ",
        )?
        else {
            return Ok(None);
        };
        match choice.as_str() {
            "q" | "quit" => return Ok(None),
            "n" if end < sessions.len() => page += 1,
            "p" if page > 0 => page -= 1,
            "n" => writeln!(writer, "Already on the last page.")?,
            "p" => writeln!(writer, "Already on the first page.")?,
            _ if choice.starts_with('/') => match matching(store, &choice[1..], filter) {
                Ok(found) => {
                    query = choice[1..].to_owned();
                    sessions = found;
                    page = 0;
                }
                Err(e) => writeln!(writer, "Search error: {}", label(&e.to_string(), 200))?,
            },
            _ => {
                let preview_number = choice
                    .strip_prefix("v ")
                    .or_else(|| choice.strip_prefix("view "));
                let number = preview_number
                    .unwrap_or(&choice)
                    .trim()
                    .parse::<usize>()
                    .ok()
                    .filter(|n| *n > 0 && *n <= rows.len());
                let Some(number) = number else {
                    writeln!(
                        writer,
                        "Choose a displayed number, v NUMBER, n, p, /REGEX, or q."
                    )?;
                    continue;
                };
                let selected = rows[number - 1].clone();
                if preview_number.is_some() {
                    match preview(store, &selected, reader, writer)? {
                        Preview::Back => continue,
                        Preview::Cancel => return Ok(None),
                        Preview::Resume => return Ok(Some(selected)),
                    }
                } else {
                    return Ok(Some(selected));
                }
            }
        }
    }
}

pub fn provider(
    session: &SessionInfo,
    reader: &mut impl BufRead,
    writer: &mut impl Write,
) -> Result<Option<String>> {
    let agents = ["claude", "codex", "devin"];
    writeln!(
        writer,
        "\nContinue {}\n{}\nChoose an agent:",
        session.key,
        label(&session.title, 120)
    )?;
    for (i, agent) in agents.iter().enumerate() {
        writeln!(
            writer,
            " {}) {} — {}",
            i + 1,
            agent,
            if *agent == session.agent {
                "original agent; native resume when supported"
            } else {
                "new session with transcript context"
            }
        )?;
    }
    loop {
        let Some(choice) = input(
            reader,
            writer,
            &format!("Agent [{}], or q to cancel > ", session.agent),
        )?
        else {
            return Ok(None);
        };
        if choice.is_empty() {
            return Ok(Some(session.agent.clone()));
        }
        if choice == "q" || choice == "quit" {
            return Ok(None);
        }
        if agents.contains(&choice.as_str()) {
            return Ok(Some(choice));
        }
        if let Ok(n) = choice.parse::<usize>()
            && (1..=agents.len()).contains(&n)
        {
            return Ok(Some(agents[n - 1].into()));
        }
        writeln!(writer, "Choose 1, 2, 3, claude, codex, or devin.")?;
    }
}

/// Raw-mode, arrow-key UI for a real terminal. Typed characters filter the list directly
/// (fzf-style) instead of needing a leading `/`; arrows/ctrl-p/ctrl-n move the selection so
/// typing never collides with navigation. Used only when both stdin and stdout are TTYs; the
/// line-based functions above remain the fallback for pipes, scripts, and tests.
///
/// Guards nest: only the outermost one switches screens, so a caller can hold one across the
/// session browser and the agent chooser without flashing the main screen between them.
pub struct TtyGuard;

static TTY_DEPTH: AtomicUsize = AtomicUsize::new(0);

impl TtyGuard {
    pub fn new() -> Result<Self> {
        if TTY_DEPTH.fetch_add(1, Ordering::SeqCst) == 0 {
            let entered = terminal::enable_raw_mode()
                .and_then(|()| execute!(io::stdout(), EnterAlternateScreen, Hide));
            if let Err(e) = entered {
                TTY_DEPTH.fetch_sub(1, Ordering::SeqCst);
                let _ = terminal::disable_raw_mode();
                return Err(e.into());
            }
        }
        Ok(Self)
    }
}

impl Drop for TtyGuard {
    fn drop(&mut self) {
        if TTY_DEPTH.fetch_sub(1, Ordering::SeqCst) == 1 {
            let _ = execute!(io::stdout(), Show, LeaveAlternateScreen);
            let _ = terminal::disable_raw_mode();
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ListKey {
    Type(char),
    Backspace,
    ClearQuery,
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
    Preview,
    Confirm,
    Cancel,
    Ignore,
}

fn classify_list_key(key: &KeyEvent) -> ListKey {
    if key.kind == KeyEventKind::Release {
        return ListKey::Ignore;
    }
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Esc => ListKey::Cancel,
        KeyCode::Char('c') if ctrl => ListKey::Cancel,
        KeyCode::Char('u') if ctrl => ListKey::ClearQuery,
        KeyCode::Char('p') if ctrl => ListKey::Up,
        KeyCode::Char('n') if ctrl => ListKey::Down,
        KeyCode::Enter => ListKey::Confirm,
        KeyCode::Tab | KeyCode::Left | KeyCode::Right => ListKey::Preview,
        KeyCode::Up => ListKey::Up,
        KeyCode::Down => ListKey::Down,
        KeyCode::PageUp => ListKey::PageUp,
        KeyCode::PageDown => ListKey::PageDown,
        KeyCode::Home => ListKey::Home,
        KeyCode::End => ListKey::End,
        KeyCode::Backspace => ListKey::Backspace,
        KeyCode::Char(c) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => ListKey::Type(c),
        _ => ListKey::Ignore,
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ProviderKey {
    Up,
    Down,
    Confirm,
    Pick(usize),
    Cancel,
    Ignore,
}

fn classify_provider_key(key: &KeyEvent) -> ProviderKey {
    if key.kind == KeyEventKind::Release {
        return ProviderKey::Ignore;
    }
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        return ProviderKey::Cancel;
    }
    match key.code {
        KeyCode::Esc => ProviderKey::Cancel,
        KeyCode::Enter => ProviderKey::Confirm,
        KeyCode::Up | KeyCode::Char('k') => ProviderKey::Up,
        KeyCode::Down | KeyCode::Char('j') => ProviderKey::Down,
        KeyCode::Char(c @ '1'..='3') => ProviderKey::Pick(c as usize - '1' as usize),
        _ => ProviderKey::Ignore,
    }
}

/// Waits up to `timeout` for a key press; resize arrives as a Null key so the caller redraws.
fn poll_key(timeout: Duration) -> Result<Option<KeyEvent>> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if !event::poll(left)? {
            return Ok(None);
        }
        match event::read()? {
            Event::Key(k) if k.kind != KeyEventKind::Release => return Ok(Some(k)),
            Event::Resize(..) => {
                return Ok(Some(KeyEvent::new(KeyCode::Null, KeyModifiers::NONE)));
            }
            _ => continue,
        }
    }
}

/// Blocks for the next key press, redrawing on resize (Null key) and ignoring anything else.
fn next_key() -> Result<KeyEvent> {
    loop {
        match event::read()? {
            Event::Key(k) if k.kind != KeyEventKind::Release => return Ok(k),
            Event::Resize(..) => return Ok(KeyEvent::new(KeyCode::Null, KeyModifiers::NONE)),
            _ => continue,
        }
    }
}

fn agent_color(agent: &str) -> Color {
    match agent {
        "claude" => Color::Magenta,
        "codex" => Color::Blue,
        "devin" => Color::Green,
        _ => Color::White,
    }
}

fn role_color(role: &str) -> Color {
    match role {
        "user" => Color::Green,
        "assistant" => Color::Magenta,
        _ => Color::DarkGrey,
    }
}

struct ListView<'a> {
    sessions: &'a [SessionInfo],
    content: &'a HashMap<String, ContentHit>,
    selected: usize,
    top: usize,
    height: usize,
    searching: bool,
    refreshing: bool,
}

fn render_list(
    out: &mut io::Stdout,
    query: &str,
    view: ListView<'_>,
    error: Option<&str>,
) -> Result<()> {
    let ListView {
        sessions,
        content,
        selected,
        top,
        height,
        searching,
        refreshing,
    } = view;
    let width = terminal::size()?.0 as usize;
    // Synchronized updates make the terminal (kitty included) show each frame whole, so the
    // clear-then-redraw is never visible as flicker.
    queue!(
        out,
        BeginSynchronizedUpdate,
        Clear(ClearType::All),
        cursor::MoveTo(0, 0)
    )?;
    queue!(
        out,
        SetAttribute(Attribute::Bold),
        SetForegroundColor(Color::Cyan),
        Print("ag resume\r\n"),
        SetAttribute(Attribute::NoBold),
        SetForegroundColor(Color::DarkGrey),
        Print(
            "type to fuzzy filter by title or content \u{b7} \u{2191}/\u{2193} or ctrl-p/ctrl-n move \u{b7} enter select \u{b7} tab preview \u{b7} esc quit\r\n\r\n"
        ),
        ResetColor,
        SetForegroundColor(Color::Green),
        Print("> "),
        ResetColor,
        Print(format!("{query}\r\n")),
    )?;
    match error {
        Some(e) => queue!(
            out,
            SetForegroundColor(Color::Red),
            Print(fit(e, width)),
            ResetColor,
            Print("\r\n")
        )?,
        None => queue!(
            out,
            SetForegroundColor(Color::DarkGrey),
            Print(format!(
                "{} matching session{}{}{}\r\n",
                sessions.len(),
                if sessions.len() == 1 { "" } else { "s" },
                if searching {
                    " \u{b7} searching transcripts\u{2026}"
                } else {
                    ""
                },
                if refreshing {
                    " \u{b7} updating index\u{2026}"
                } else {
                    ""
                }
            )),
            ResetColor
        )?,
    }
    match sessions.get(selected).and_then(|s| content.get(&s.key)) {
        Some(hit) => queue!(
            out,
            SetForegroundColor(Color::Yellow),
            Print(fit(&format!("content match: {}", hit.snippet), width)),
            ResetColor,
            Print("\r\n")
        )?,
        None => queue!(out, Print("\r\n"))?,
    }
    let end = (top + height).min(sessions.len());
    for (i, s) in sessions[top.min(sessions.len())..end].iter().enumerate() {
        let idx = top + i;
        let marker = if content.contains_key(&s.key) {
            "*"
        } else {
            ""
        };
        let tag = format!("[{}]{marker}", s.agent);
        let rest = format!(
            " {}{}  \u{b7}  {}  \u{b7}  {}",
            label(&s.title, 60),
            if s.history_only {
                " [history only]"
            } else {
                ""
            },
            s.updated_at.as_deref().unwrap_or("unknown date"),
            label(s.cwd.as_deref().unwrap_or("unknown directory"), 60)
        );
        let budget = width.saturating_sub(cells(&tag));
        let mut rest = fit(&rest, budget);
        let pad = width.saturating_sub(cells(&tag) + cells(&rest));
        rest.extend(std::iter::repeat_n(' ', pad));
        if idx == selected {
            queue!(
                out,
                SetAttribute(Attribute::Reverse),
                Print(&tag),
                Print(&rest),
                SetAttribute(Attribute::NoReverse)
            )?;
        } else {
            queue!(
                out,
                SetForegroundColor(agent_color(&s.agent)),
                Print(format!("[{}]", s.agent)),
                ResetColor,
                SetForegroundColor(Color::Yellow),
                Print(marker),
                ResetColor,
                Print(&rest)
            )?;
        }
        queue!(out, Print("\r\n"))?;
    }
    if sessions.is_empty() {
        queue!(out, Print("No matches. Backspace to widen the filter.\r\n"))?;
    }
    queue!(out, EndSynchronizedUpdate)?;
    out.flush()?;
    Ok(())
}

fn run_preview_tty(
    store: &Store,
    session: &SessionInfo,
    start_ordinal: Option<i64>,
    out: &mut io::Stdout,
) -> Result<Preview> {
    execute!(out, BeginSynchronizedUpdate, Show, LeaveAlternateScreen)?;
    let result = (|| -> Result<Preview> {
        let mut page = start_ordinal
            .and_then(|ordinal| {
                store
                    .read_offset_for(&session.key, ordinal, &Filter::default())
                    .ok()
            })
            .map(|offset| offset / PREVIEW_SIZE)
            .unwrap_or(0);
        loop {
            let transcript = store.read(
                &session.key,
                &Filter::default(),
                PREVIEW_SIZE,
                page * PREVIEW_SIZE,
                None,
            )?;
            queue!(
                out,
                BeginSynchronizedUpdate,
                Clear(ClearType::All),
                cursor::MoveTo(0, 0)
            )?;
            queue!(
                out,
                SetAttribute(Attribute::Bold),
                SetForegroundColor(Color::Cyan),
                Print(format!("{}\r\n", label(&session.title, 120))),
                SetAttribute(Attribute::NoBold),
                ResetColor,
                SetForegroundColor(agent_color(&session.agent)),
                Print(format!("{}\r\n", session.key)),
                ResetColor,
                SetForegroundColor(Color::DarkGrey),
                Print(format!(
                    "Directory: {}\r\n",
                    label(session.cwd.as_deref().unwrap_or("unknown"), 160)
                )),
                Print(format!("Source: {}\r\n", label(&session.origin, 200))),
                ResetColor,
            )?;
            if session.history_only {
                queue!(
                    out,
                    SetForegroundColor(Color::Yellow),
                    Print("PROMPT HISTORY ONLY: assistant replies are unavailable.\r\n"),
                    ResetColor
                )?;
            }
            queue!(out, Print(format!("Transcript page {}\r\n\r\n", page + 1)))?;
            for (i, m) in transcript.messages.iter().enumerate() {
                queue!(
                    out,
                    SetForegroundColor(role_color(&m.role)),
                    Print(format!(
                        "[{}] {} / {} \u{b7} chars {}..{} of {}\r\n",
                        page * PREVIEW_SIZE + i + 1,
                        m.role,
                        m.kind,
                        m.text_offset,
                        m.text_offset + m.text.chars().count(),
                        m.total_text_chars
                    )),
                    ResetColor,
                )?;
                for line in preview_text(&m.text).lines() {
                    queue!(out, Print(line), Print("\r\n"))?;
                }
                queue!(out, Print("\r\n"))?;
            }
            if transcript.messages.is_empty() {
                queue!(out, Print("No readable entries on this branch.\r\n"))?;
            }
            queue!(
                out,
                SetForegroundColor(Color::DarkGrey),
                Print(
                    "\u{2191}/\u{2193} or \u{2190}/\u{2192} page \u{b7} enter resume \u{b7} esc back\r\n"
                ),
                ResetColor,
                EndSynchronizedUpdate,
            )?;
            out.flush()?;
            match classify_list_key(&next_key()?) {
                ListKey::Confirm => return Ok(Preview::Resume),
                ListKey::Cancel => return Ok(Preview::Back),
                ListKey::Down | ListKey::PageDown if transcript.has_more => page += 1,
                ListKey::Up | ListKey::PageUp if page > 0 => page -= 1,
                _ => {}
            }
        }
    })();
    execute!(out, BeginSynchronizedUpdate, Hide, EnterAlternateScreen)?;
    result
}

/// Keyboard equivalent of [`browse`]: typing fuzzy-filters live, arrows move, enter selects.
pub fn browse_tty(store: &Store, initial_query: Option<&str>) -> Result<Option<SessionInfo>> {
    browse_tty_filtered(store, initial_query, &Filter::default(), None)
}

/// `refresh`, when given, signals that a background `ag index` finished; the browser opens on
/// the cached index right away and reloads sessions and transcript matches at that point.
pub fn browse_tty_filtered(
    store: &Store,
    initial_query: Option<&str>,
    filter: &Filter,
    mut refresh: Option<mpsc::Receiver<()>>,
) -> Result<Option<SessionInfo>> {
    let seed_query = initial_query.unwrap_or("");
    let mut recent = store.list(filter, 100_001, 0)?;
    ensure!(
        recent.len() <= 100_000,
        "too many sessions for the interactive browser; use ag search with filters"
    );
    let mut content = content_hits(store, seed_query, None)?;
    let mut sessions = rank(&recent, seed_query, &content);
    ensure!(
        !sessions.is_empty() || !seed_query.is_empty(),
        "{}",
        if filter.cwd.is_some() {
            "no recent sessions match the current directory; run ag index if sessions are missing"
        } else {
            "no recent sessions are indexed; run ag index first"
        }
    );
    let search = ContentSearch::start(store, seed_query, content.clone())?;
    let mut query = seed_query.to_owned();
    // The query that `content` reflects; differs from `query` while a search is running.
    let mut searched = query.clone();
    let mut error: Option<String> = None;
    let mut selected = 0usize;
    let mut top = 0usize;
    let _guard = TtyGuard::new()?;
    let mut out = io::stdout();
    loop {
        if selected >= sessions.len() {
            selected = sessions.len().saturating_sub(1);
        }
        let rows = terminal::size()?.1 as usize;
        let height = rows.saturating_sub(7).max(1);
        if selected < top {
            top = selected;
        } else if selected >= top + height {
            top = selected + 1 - height;
        }
        render_list(
            &mut out,
            &query,
            ListView {
                sessions: &sessions,
                content: &content,
                selected,
                top,
                height,
                searching: searched != query,
                refreshing: refresh.is_some(),
            },
            error.as_deref(),
        )?;
        let key = if searched == query && refresh.is_none() {
            next_key()?
        } else {
            // Wait for a key, the transcript search, or the index refresh, whichever is first.
            let Some(key) = poll_key(Duration::from_millis(15))? else {
                let finished = refresh
                    .as_ref()
                    .is_some_and(|done| !matches!(done.try_recv(), Err(mpsc::TryRecvError::Empty)));
                if finished {
                    refresh = None;
                    let current = sessions.get(selected).map(|s| s.key.clone());
                    recent = store.list(filter, 100_001, 0)?;
                    sessions = rank(&recent, &query, &content);
                    if !query.is_empty() {
                        searched.clear();
                        search.research(&query);
                    }
                    if let Some(i) = current.and_then(|k| sessions.iter().position(|s| s.key == k))
                    {
                        selected = i;
                    }
                }
                while let Ok((done, result)) = search.results.try_recv() {
                    if done != query {
                        continue;
                    }
                    match result {
                        Ok(hits) => {
                            content = hits;
                            error = None;
                        }
                        Err(e) => error = Some(e),
                    }
                    searched = done;
                    sessions = rank(&recent, &query, &content);
                }
                continue;
            };
            key
        };
        let before = query.len();
        match classify_list_key(&key) {
            ListKey::Cancel => return Ok(None),
            ListKey::Confirm => {
                if let Some(s) = sessions.get(selected) {
                    return Ok(Some(s.clone()));
                }
            }
            ListKey::Preview => {
                if let Some(s) = sessions.get(selected).cloned() {
                    let start = content.get(&s.key).map(|hit| hit.ordinal);
                    match run_preview_tty(store, &s, start, &mut out)? {
                        Preview::Resume => return Ok(Some(s)),
                        Preview::Cancel => return Ok(None),
                        Preview::Back => {}
                    }
                }
            }
            ListKey::Up => selected = selected.saturating_sub(1),
            ListKey::Down => {
                if selected + 1 < sessions.len() {
                    selected += 1;
                }
            }
            ListKey::PageUp => selected = selected.saturating_sub(height),
            ListKey::PageDown => {
                selected = (selected + height).min(sessions.len().saturating_sub(1));
            }
            ListKey::Home => selected = 0,
            ListKey::End => selected = sessions.len().saturating_sub(1),
            ListKey::Backspace => {
                query.pop();
            }
            ListKey::ClearQuery => query.clear(),
            ListKey::Type(c) => query.push(c),
            ListKey::Ignore => {}
        }
        if query.len() != before {
            // Rank by title right away; transcript matches follow from the background search.
            // Until then the last content hits stand in, so few rows come and go.
            sessions = rank(&recent, &query, &content);
            selected = 0;
            top = 0;
            if query.is_empty() {
                content.clear();
                searched.clear();
                sessions = rank(&recent, &query, &content);
            }
            search.search(&query);
        }
    }
}

/// Keyboard equivalent of [`provider`]: up/down or digit keys choose the agent.
pub fn provider_tty(session: &SessionInfo) -> Result<Option<String>> {
    let agents = ["claude", "codex", "devin"];
    let mut selected = agents.iter().position(|a| *a == session.agent).unwrap_or(0);
    let _guard = TtyGuard::new()?;
    let mut out = io::stdout();
    loop {
        queue!(
            out,
            BeginSynchronizedUpdate,
            Clear(ClearType::All),
            cursor::MoveTo(0, 0)
        )?;
        queue!(
            out,
            SetAttribute(Attribute::Bold),
            SetForegroundColor(Color::Cyan),
            Print(format!("Continue {}\r\n", session.key)),
            SetAttribute(Attribute::NoBold),
            ResetColor,
            Print(format!("{}\r\n\r\n", label(&session.title, 120))),
            SetForegroundColor(Color::DarkGrey),
            Print(
                "Choose an agent \u{2014} \u{2191}/\u{2193} move \u{b7} enter confirm \u{b7} esc cancel\r\n\r\n"
            ),
            ResetColor,
        )?;
        for (i, agent) in agents.iter().enumerate() {
            let desc = if *agent == session.agent {
                "original agent; native resume when supported"
            } else {
                "new session with transcript context"
            };
            let marker = format!("{} ", if i == selected { ">" } else { " " });
            let rest = format!("{agent} \u{2014} {desc}");
            if i == selected {
                queue!(
                    out,
                    SetAttribute(Attribute::Reverse),
                    Print(&marker),
                    Print(&rest),
                    SetAttribute(Attribute::NoReverse)
                )?;
            } else {
                queue!(
                    out,
                    Print(&marker),
                    SetForegroundColor(agent_color(agent)),
                    Print(&rest),
                    ResetColor
                )?;
            }
            queue!(out, Print("\r\n"))?;
        }
        queue!(out, EndSynchronizedUpdate)?;
        out.flush()?;
        match classify_provider_key(&next_key()?) {
            ProviderKey::Cancel => return Ok(None),
            ProviderKey::Confirm => return Ok(Some(agents[selected].to_owned())),
            ProviderKey::Pick(i) => return Ok(Some(agents[i].to_owned())),
            ProviderKey::Up => selected = selected.checked_sub(1).unwrap_or(agents.len() - 1),
            ProviderKey::Down => selected = (selected + 1) % agents.len(),
            ProviderKey::Ignore => {}
        }
    }
}

#[cfg(test)]
mod fuzzy_tests {
    use super::fuzzy_score;

    #[test]
    fn missing_character_does_not_match() {
        assert_eq!(fuzzy_score("clipboard handler", "xyz"), None);
    }

    #[test]
    fn scattered_subsequence_still_matches() {
        assert!(fuzzy_score("clipboard handler", "cbh").is_some());
    }

    #[test]
    fn contiguous_and_boundary_matches_outrank_scattered_ones() {
        let tight = fuzzy_score("fix clipboard paste bug", "clip").unwrap();
        let scattered = fuzzy_score("fix clipboard paste bug", "cpbg").unwrap();
        assert!(tight > scattered);
    }

    #[test]
    fn a_long_word_spelled_across_ids_and_paths_is_not_a_match() {
        let noise = "codex can you take a look 01a0d4-scout-tailscale /home/example/Projects/sample-workspace-experimental";
        assert_eq!(fuzzy_score(noise, "solidcraft"), None);
    }

    #[test]
    fn a_tight_match_later_in_the_line_beats_a_loose_one_at_its_start() {
        let line = "codex scattered lines in docs /home/me/Projects/solid";
        assert!(fuzzy_score(line, "solid").unwrap() > fuzzy_score(line, "sold").unwrap_or(0));
    }

    #[test]
    fn empty_query_matches_everything_with_zero_score() {
        assert_eq!(fuzzy_score("anything", ""), Some(0));
    }

    #[test]
    fn case_is_ignored() {
        assert_eq!(
            fuzzy_score("CLIPBOARD", "clip"),
            fuzzy_score("clipboard", "clip")
        );
    }
}

#[cfg(test)]
mod content_search_tests {
    use super::*;
    use crate::{
        index,
        model::{Format, Source},
    };
    use serde_json::json;
    use tempfile::TempDir;

    fn fixture(root: &std::path::Path) -> Store {
        let mut store = Store::open(&root.join("index.sqlite")).unwrap();
        let dir = root.join("codex/sessions");
        std::fs::create_dir_all(&dir).unwrap();
        let values = [
            json!({"type":"session_meta","payload":{"id":"codex-00","cwd":root.to_string_lossy(),"source":"cli"}}),
            json!({"type":"response_item","timestamp":"2026-10-19T12:00:00Z","payload":{"type":"message","id":"user","role":"user","content":[{"type":"input_text","text":"hello there"}]}}),
            json!({"type":"response_item","timestamp":"2026-10-19T12:00:01Z","payload":{"type":"message","id":"assistant","role":"assistant","content":[{"type":"output_text","text":"found the zylophone bug in the renderer"}]}}),
        ];
        let path = dir.join("rollout-00.jsonl");
        std::fs::write(
            &path,
            values.iter().map(|v| format!("{v}\n")).collect::<String>(),
        )
        .unwrap();
        assert_eq!(
            index::index(
                &mut store,
                &[Source {
                    format: Format::Codex,
                    path
                }],
                false,
                false
            )
            .failed,
            0
        );
        store
    }

    #[test]
    fn a_query_only_present_in_transcript_content_still_surfaces_the_session() {
        let temp = TempDir::new().unwrap();
        let store = fixture(temp.path());
        let (sessions, content) = fuzzy_matching(&store, "zylophone", None).unwrap();
        assert_eq!(sessions.len(), 1);
        let hit = content.get(&sessions[0].key).expect("content hit recorded");
        assert!(hit.snippet.contains("zylophone"));
    }

    #[test]
    fn a_query_matching_nothing_returns_no_sessions_and_no_content_hits() {
        let temp = TempDir::new().unwrap();
        let store = fixture(temp.path());
        let (sessions, content) = fuzzy_matching(&store, "nonexistentword", None).unwrap();
        assert!(sessions.is_empty());
        assert!(content.is_empty());
    }

    fn session(key: &str, title: &str, cwd: &str) -> SessionInfo {
        SessionInfo {
            key: key.into(),
            agent: "codex".into(),
            native_id: key.into(),
            title: title.into(),
            cwd: Some(cwd.into()),
            model: None,
            updated_at: None,
            parent_session: None,
            is_subagent: false,
            history_only: false,
            native_resume: true,
            origin: String::new(),
            message_count: 1,
            variant_id: 1,
        }
    }

    #[test]
    fn exact_title_then_transcript_matches_rank_above_fuzzy_noise() {
        let recent = vec![
            session("codex:01a0-sol-id", "scout lines in docs", "/home/me/craft"),
            session("codex:b", "oled display question", "/home/me/oled-thing"),
            session("codex:c", "Solidcraft server setup", "/home/me/x"),
        ];
        let content = HashMap::from([(
            "codex:b".to_owned(),
            ContentHit {
                ordinal: 1,
                snippet: "solidcraft".into(),
                variant_id: 2,
            },
        )]);
        let keys: Vec<_> = rank(&recent, "solidcraft", &content)
            .into_iter()
            .map(|s| s.key)
            .collect();
        assert_eq!(keys, ["codex:c", "codex:b", "codex:01a0-sol-id"]);
    }

    #[test]
    fn background_search_reports_only_the_newest_query() {
        let temp = TempDir::new().unwrap();
        let store = fixture(temp.path());
        let search = ContentSearch::start(&store, "", HashMap::new()).unwrap();
        for query in ["z", "zy", "zylo", "zylophone"] {
            search.search(query);
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let (query, hits) = search
                .results
                .recv_timeout(deadline - std::time::Instant::now())
                .unwrap();
            if query == "zylophone" {
                assert_eq!(hits.unwrap().len(), 1);
                break;
            }
        }
    }

    #[test]
    fn extending_a_query_rescans_only_sessions_that_already_matched() {
        let temp = TempDir::new().unwrap();
        let store = fixture(temp.path());
        let (_, wide) = fuzzy_matching(&store, "zylo", None).unwrap();
        let (_, narrowed) = fuzzy_matching(&store, "zylophone", Some(("zylo", &wide))).unwrap();
        assert_eq!(narrowed.len(), 1);
        let (_, none) =
            fuzzy_matching(&store, "zylophone", Some(("zylo", &HashMap::new()))).unwrap();
        assert!(
            none.is_empty(),
            "narrowing must not search outside the previous hits"
        );
        let (_, widened) = fuzzy_matching(&store, "zylo", Some(("zylophone", &none))).unwrap();
        assert_eq!(
            widened.len(),
            1,
            "a shorter query searches everything again"
        );
    }
}

#[cfg(test)]
mod tty_tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl_key(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    #[test]
    fn typing_filters_instead_of_colliding_with_navigation_letters() {
        for c in ['q', 'n', 'p', 'j', 'k', 'r', 'b'] {
            assert_eq!(classify_list_key(&key(KeyCode::Char(c))), ListKey::Type(c));
        }
        assert_eq!(classify_list_key(&key(KeyCode::Up)), ListKey::Up);
        assert_eq!(classify_list_key(&key(KeyCode::Down)), ListKey::Down);
        assert_eq!(classify_list_key(&key(KeyCode::Enter)), ListKey::Confirm);
        assert_eq!(classify_list_key(&key(KeyCode::Esc)), ListKey::Cancel);
        assert_eq!(classify_list_key(&key(KeyCode::Tab)), ListKey::Preview);
        assert_eq!(classify_list_key(&ctrl_key('c')), ListKey::Cancel);
        assert_eq!(classify_list_key(&ctrl_key('p')), ListKey::Up);
        assert_eq!(classify_list_key(&ctrl_key('n')), ListKey::Down);
        assert_eq!(classify_list_key(&ctrl_key('u')), ListKey::ClearQuery);
    }

    #[test]
    fn release_events_and_alt_combos_are_ignored() {
        let mut release = key(KeyCode::Char('a'));
        release.kind = KeyEventKind::Release;
        assert_eq!(classify_list_key(&release), ListKey::Ignore);
        assert_eq!(
            classify_list_key(&KeyEvent::new(KeyCode::Char('a'), KeyModifiers::ALT)),
            ListKey::Ignore
        );
    }

    #[test]
    fn provider_menu_accepts_arrows_and_digit_shortcuts() {
        assert_eq!(
            classify_provider_key(&key(KeyCode::Down)),
            ProviderKey::Down
        );
        assert_eq!(classify_provider_key(&key(KeyCode::Up)), ProviderKey::Up);
        assert_eq!(
            classify_provider_key(&key(KeyCode::Char('2'))),
            ProviderKey::Pick(1)
        );
        assert_eq!(
            classify_provider_key(&key(KeyCode::Enter)),
            ProviderKey::Confirm
        );
        assert_eq!(
            classify_provider_key(&key(KeyCode::Esc)),
            ProviderKey::Cancel
        );
        assert_eq!(classify_provider_key(&ctrl_key('c')), ProviderKey::Cancel);
    }
}
