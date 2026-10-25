use crate::model::{Message, Parsed, Source};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::Serialize;
use std::{fs, path::Path, time::Duration};

const APPLICATION_ID: i64 = 0x41475353;
pub const READ_CHUNK_CHARS: usize = 2000;
const SCHEMA: &str = r#"
CREATE TABLE sources (
 id INTEGER PRIMARY KEY, path TEXT NOT NULL UNIQUE, format TEXT NOT NULL,
 stamp TEXT NOT NULL, digest TEXT NOT NULL, complete INTEGER NOT NULL,
 indexed_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
 warnings TEXT NOT NULL, ignored_records INTEGER NOT NULL
);
CREATE TABLE variants (
 id INTEGER PRIMARY KEY, source_id INTEGER NOT NULL REFERENCES sources(id) ON DELETE CASCADE,
 session_key TEXT NOT NULL, agent TEXT NOT NULL, native_id TEXT NOT NULL, title TEXT NOT NULL,
 cwd TEXT, model TEXT, updated_at TEXT, parent_session TEXT,
 is_subagent INTEGER NOT NULL, history_only INTEGER NOT NULL, native_resume INTEGER NOT NULL,
 priority INTEGER NOT NULL, origin TEXT NOT NULL, message_count INTEGER NOT NULL,
 UNIQUE(source_id, session_key)
);
CREATE INDEX variants_session ON variants(session_key);
CREATE TABLE messages (
 id INTEGER PRIMARY KEY, variant_id INTEGER NOT NULL REFERENCES variants(id) ON DELETE CASCADE,
 ordinal INTEGER NOT NULL, message_id TEXT, parent_id TEXT, timestamp TEXT,
 role TEXT NOT NULL, kind TEXT NOT NULL, text TEXT NOT NULL, active INTEGER NOT NULL, locator TEXT NOT NULL
);
CREATE INDEX messages_variant ON messages(variant_id, ordinal);
CREATE VIRTUAL TABLE messages_fts USING fts5(text, content='messages', content_rowid='id', tokenize='unicode61 remove_diacritics 2');
CREATE VIEW current_sessions AS
 SELECT * FROM (
   SELECT variants.*, row_number() OVER (
     PARTITION BY session_key ORDER BY priority DESC, message_count DESC, origin ASC, id ASC
   ) AS preference FROM variants
 ) WHERE preference=1;
PRAGMA user_version=2;
"#;

pub struct Store {
    pub conn: Connection,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionInfo {
    pub key: String,
    pub agent: String,
    pub native_id: String,
    pub title: String,
    pub cwd: Option<String>,
    pub model: Option<String>,
    pub updated_at: Option<String>,
    pub parent_session: Option<String>,
    pub is_subagent: bool,
    pub history_only: bool,
    pub native_resume: bool,
    pub origin: String,
    pub message_count: i64,
    pub variant_id: i64,
}

fn session_row(r: &Row<'_>) -> rusqlite::Result<SessionInfo> {
    Ok(SessionInfo {
        key: r.get(0)?,
        agent: r.get(1)?,
        native_id: r.get(2)?,
        title: r.get(3)?,
        cwd: r.get(4)?,
        model: r.get(5)?,
        updated_at: r.get(6)?,
        parent_session: r.get(7)?,
        is_subagent: r.get(8)?,
        history_only: r.get(9)?,
        native_resume: r.get(10)?,
        origin: r.get(11)?,
        message_count: r.get(12)?,
        variant_id: r.get(13)?,
    })
}
const SESSION_COLUMNS: &str = "s.session_key,s.agent,s.native_id,s.title,s.cwd,s.model,s.updated_at,s.parent_session,s.is_subagent,s.history_only,s.native_resume,s.origin,s.message_count,s.id";

#[derive(Debug, Default)]
pub struct Filter {
    /// Match only this directory instead of also including its descendants.
    pub cwd_exact: bool,
    pub agent: Option<String>,
    pub cwd: Option<String>,
    pub include_subagents: bool,
    pub all_branches: bool,
    pub include_internal: bool,
    /// Regex search only: scan just these variants (the picker narrows as a query grows).
    pub variants: Option<Vec<i64>>,
}

#[derive(Debug, Serialize)]
pub struct SearchHit {
    pub session: SessionInfo,
    pub ordinal: i64,
    pub role: String,
    pub kind: String,
    pub locator: String,
    pub snippet: String,
    pub score: f64,
}

#[derive(Debug, Serialize)]
pub struct SessionMatch {
    pub session: SessionInfo,
    pub matches: usize,
    pub ordinal: i64,
    pub role: String,
    pub locator: String,
    pub snippet: String,
}

#[derive(Debug, Serialize)]
pub struct Transcript {
    pub session: SessionInfo,
    pub variants: Vec<SessionInfo>,
    pub offset: usize,
    pub total_messages: usize,
    pub total_entries: usize,
    pub has_more: bool,
    pub messages: Vec<Message>,
}

impl Store {
    pub fn read_offset_for(&self, key: &str, ordinal: i64, filter: &Filter) -> Result<usize> {
        let session = self.resolve(key)?;
        let count:i64=self.conn.query_row(&format!("SELECT coalesce(sum(max(1,(length(text)+{READ_CHUNK_CHARS}-1)/{READ_CHUNK_CHARS})),0) FROM messages WHERE variant_id=?1 AND ordinal<?2 AND (?3 OR active) AND (?4 OR (role IN ('user','assistant','tool') AND kind NOT IN ('reasoning','context','compaction')))"),params![session.variant_id,ordinal,filter.all_branches,filter.include_internal],|r|r.get(0))?;
        Ok(count as usize)
    }

    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            let exists = parent.exists();
            fs::create_dir_all(parent)?;
            #[cfg(unix)]
            if !exists {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
            }
            #[cfg(not(unix))]
            let _ = exists;
        }
        if !path.exists() {
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            options.open(path)?;
        }
        let mut conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(10))?;
        let app: i64 = conn.query_row("PRAGMA application_id", [], |r| r.get(0))?;
        let count: i64 = conn.query_row(
            "SELECT count(*) FROM sqlite_master WHERE name NOT LIKE 'sqlite_%'",
            [],
            |r| r.get(0),
        )?;
        ensure!(
            app == APPLICATION_ID || count == 0,
            "{} is not an agent-sessions index; refusing to modify another database",
            path.display()
        );
        if count == 0 {
            let tx = conn.transaction()?;
            tx.execute_batch(SCHEMA)?;
            tx.pragma_update(None, "application_id", APPLICATION_ID)?;
            tx.commit()?;
        }
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version == 1 {
            // Version 1 kept FTS in sync with per-row triggers; `replace` now does it per source.
            conn.execute_batch(
                "BEGIN IMMEDIATE; DROP TRIGGER IF EXISTS messages_ai; DROP TRIGGER IF EXISTS messages_ad; PRAGMA user_version=2; COMMIT;",
            )?;
        }
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        ensure!(version == 2, "unsupported index schema {version}");
        conn.execute_batch(
            "PRAGMA foreign_keys=ON; PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;",
        )?;
        Ok(Self { conn })
    }

    pub fn cached(&self, path: &str) -> Result<Option<(String, String, bool)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT stamp,digest,complete FROM sources WHERE path=?",
                [path],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?)
    }

    /// Fingerprints of every indexed source, keyed by path, as `cached` returns them.
    pub fn cached_all(&self) -> Result<std::collections::HashMap<String, (String, String, bool)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT path,stamp,digest,complete FROM sources")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?, r.get(3)?))))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Replace one source atomically, including FTS entries. A failed parse never reaches here.
    pub fn replace(
        &mut self,
        source: &Source,
        stamp: &str,
        digest: &str,
        parsed: &Parsed,
    ) -> Result<()> {
        let path = source.path.to_str().context("source path is not UTF-8")?;
        let tx = self.conn.transaction()?;
        // FTS rows are written in one statement per source, not by per-row triggers: FTS5
        // flushes its buffered terms at every statement savepoint, so a row trigger made one
        // index segment per message and spent most of an import merging them.
        tx.execute("INSERT INTO messages_fts(messages_fts,rowid,text) SELECT 'delete',m.id,m.text FROM sources s JOIN variants v ON v.source_id=s.id JOIN messages m ON m.variant_id=v.id WHERE s.path=?", [path])?;
        tx.execute("DELETE FROM sources WHERE path=?", [path])?;
        tx.execute("INSERT INTO sources(path,format,stamp,digest,complete,warnings,ignored_records) VALUES(?,?,?,?,?,?,?)",params![path,serde_json::to_string(&source.format)?,stamp,digest,!parsed.incomplete,serde_json::to_string(&parsed.warnings)?,i64::try_from(parsed.ignored_records)?])?;
        let source_id = tx.last_insert_rowid();
        {
            let mut variant = tx.prepare("INSERT INTO variants(source_id,session_key,agent,native_id,title,cwd,model,updated_at,parent_session,is_subagent,history_only,native_resume,priority,origin,message_count) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)")?;
            let mut msg = tx.prepare("INSERT INTO messages(variant_id,ordinal,message_id,parent_id,timestamp,role,kind,text,active,locator) VALUES(?,?,?,?,?,?,?,?,?,?)")?;
            for s in &parsed.sessions {
                variant.execute(params![
                    source_id,
                    s.key,
                    s.agent,
                    s.native_id,
                    s.title,
                    s.cwd,
                    s.model,
                    s.updated_at,
                    s.parent_session,
                    s.is_subagent,
                    s.history_only,
                    s.native_resume,
                    s.priority,
                    s.origin,
                    s.messages.len() as i64
                ])?;
                let variant_id = tx.last_insert_rowid();
                for m in &s.messages {
                    msg.execute(params![
                        variant_id,
                        m.ordinal,
                        m.id,
                        m.parent_id,
                        m.timestamp,
                        m.role,
                        m.kind,
                        m.text,
                        m.active,
                        m.locator
                    ])?;
                }
            }
        }
        tx.execute("INSERT INTO messages_fts(rowid,text) SELECT m.id,m.text FROM variants v JOIN messages m ON m.variant_id=v.id WHERE v.source_id=?", [source_id])?;
        tx.commit()?;
        Ok(())
    }

    pub fn list(&self, filter: &Filter, limit: usize, offset: usize) -> Result<Vec<SessionInfo>> {
        let sql = format!(
            "SELECT {SESSION_COLUMNS} FROM current_sessions s WHERE (?1 IS NULL OR s.agent=?1) AND (?2 IS NULL OR s.cwd=?2 OR (NOT ?6 AND substr(s.cwd,1,length(?2)+1)=?2||'/')) AND (?3 OR NOT s.is_subagent) ORDER BY s.updated_at DESC,s.session_key LIMIT ?4 OFFSET ?5"
        );
        Ok(self
            .conn
            .prepare(&sql)?
            .query_map(
                params![
                    filter.agent,
                    filter.cwd,
                    filter.include_subagents,
                    limit as i64,
                    offset as i64,
                    filter.cwd_exact
                ],
                session_row,
            )?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn resolve(&self, id: &str) -> Result<SessionInfo> {
        let sql = format!(
            "SELECT {SESSION_COLUMNS} FROM current_sessions s WHERE s.session_key=?1 OR s.native_id=?1 OR substr(s.session_key,1,length(?1))=?1 ORDER BY s.session_key LIMIT 3"
        );
        let rows: Vec<_> = self
            .conn
            .prepare(&sql)?
            .query_map([id], session_row)?
            .collect::<rusqlite::Result<_>>()?;
        if let Some(exact) = rows.iter().find(|r| r.key == id) {
            return Ok(exact.clone());
        }
        match rows.len() {
            0 => bail!("no indexed session matches {id:?}"),
            1 => Ok(rows.into_iter().next().unwrap()),
            _ => bail!("ambiguous session ID {id:?}; use the full agent-prefixed key"),
        }
    }

    pub fn search(
        &self,
        query: &str,
        raw_fts: bool,
        filter: &Filter,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<SearchHit>> {
        ensure!(!query.trim().is_empty(), "search query must not be empty");
        let q = if raw_fts {
            query.to_owned()
        } else {
            query
                .split_whitespace()
                .map(|part| format!("\"{}\"", part.replace('"', "\"\"")))
                .collect::<Vec<_>>()
                .join(" AND ")
        };
        let sql = format!(
            "SELECT {SESSION_COLUMNS},m.ordinal,m.role,m.kind,m.locator,substr(snippet(messages_fts,0,'[',']',' … ',32),1,400),bm25(messages_fts) FROM messages_fts JOIN messages m ON m.id=messages_fts.rowid JOIN current_sessions s ON s.id=m.variant_id WHERE messages_fts MATCH ?1 AND (?2 IS NULL OR s.agent=?2) AND (?3 IS NULL OR s.cwd=?3 OR (NOT ?9 AND substr(s.cwd,1,length(?3)+1)=?3||'/')) AND (?4 OR NOT s.is_subagent) AND (?5 OR m.active) AND (?6 OR (m.role IN ('user','assistant','tool') AND m.kind NOT IN ('reasoning','context','compaction'))) ORDER BY bm25(messages_fts),s.session_key,m.ordinal LIMIT ?7 OFFSET ?8"
        );
        let rows = self
            .conn
            .prepare(&sql)?
            .query_map(
                params![
                    q,
                    filter.agent,
                    filter.cwd,
                    filter.include_subagents,
                    filter.all_branches,
                    filter.include_internal,
                    limit as i64,
                    offset as i64,
                    filter.cwd_exact
                ],
                |r| {
                    Ok(SearchHit {
                        session: session_row(r)?,
                        ordinal: r.get(14)?,
                        role: r.get(15)?,
                        kind: r.get(16)?,
                        locator: r.get(17)?,
                        snippet: r.get(18)?,
                        score: r.get(19)?,
                    })
                },
            )?
            .collect::<rusqlite::Result<_>>()
            .context("invalid FTS query or index search failed")?;
        Ok(rows)
    }

    /// One result per canonical session, regardless of the number of matching entries.
    pub fn search_sessions(
        &self,
        query: &str,
        regex: bool,
        raw_fts: bool,
        filter: &Filter,
    ) -> Result<Vec<SessionMatch>> {
        Ok(self
            .search_sessions_page(query, regex, raw_fts, filter, 0, usize::MAX)?
            .1)
    }

    /// Like `search_sessions`, but returns the total session count and only one page of
    /// results. FTS excerpts are built only for that page, since `snippet()` is costly.
    pub fn search_sessions_page(
        &self,
        query: &str,
        regex: bool,
        raw_fts: bool,
        filter: &Filter,
        offset: usize,
        limit: usize,
    ) -> Result<(usize, Vec<SessionMatch>)> {
        ensure!(!query.trim().is_empty(), "search query must not be empty");
        if regex {
            let pattern = regex::RegexBuilder::new(query)
                .size_limit(10 * 1024 * 1024)
                .build()
                .context("invalid Rust regex")?;
            let restrict = filter.variants.as_ref().map_or(String::new(), |ids| {
                let ids: Vec<_> = ids.iter().map(i64::to_string).collect();
                format!(" AND m.variant_id IN ({})", ids.join(","))
            });
            let sql = format!(
                "SELECT {SESSION_COLUMNS},m.ordinal,m.role,m.locator,m.text,m.id FROM messages m JOIN current_sessions s ON s.id=m.variant_id WHERE (?1 IS NULL OR s.agent=?1) AND (?2 IS NULL OR s.cwd=?2 OR (NOT ?6 AND substr(s.cwd,1,length(?2)+1)=?2||'/')) AND (?3 OR NOT s.is_subagent) AND (?4 OR m.active) AND (?5 OR (m.role IN ('user','assistant','tool') AND m.kind NOT IN ('reasoning','context','compaction'))){restrict}"
            );
            // No ORDER BY: sorting every entry's text is slower than tracking the earliest match.
            let mut stmt = self.conn.prepare(&sql)?;
            let mut rows = stmt.query(params![
                filter.agent,
                filter.cwd,
                filter.include_subagents,
                filter.all_branches,
                filter.include_internal,
                filter.cwd_exact
            ])?;
            let mut matches = std::collections::BTreeMap::<String, (i64, SessionMatch)>::new();
            while let Some(row) = rows.next()? {
                // Borrow the text from SQLite; copying every entry costs more than matching it.
                let body = row.get_ref(17)?.as_str()?;
                if let Some(found) = pattern.find(body) {
                    let ordinal: i64 = row.get(14)?;
                    let id: i64 = row.get(18)?;
                    let mut count = 1;
                    if let Some((first, hit)) = matches.get_mut(row.get_ref(0)?.as_str()?) {
                        hit.matches += 1;
                        if (hit.ordinal, *first) <= (ordinal, id) {
                            continue;
                        }
                        count = hit.matches;
                    }
                    let mut start = found.start().saturating_sub(90);
                    while !body.is_char_boundary(start) {
                        start += 1;
                    }
                    let mut end = found.end().saturating_add(160).min(body.len());
                    // Keep snippets bounded even when the regex matches an entire large entry.
                    end = end.min(start.saturating_add(400));
                    while !body.is_char_boundary(end) {
                        end -= 1;
                    }
                    let snippet = format!(
                        "{}{}{}",
                        if start > 0 { "… " } else { "" },
                        &body[start..end],
                        if end < body.len() { " …" } else { "" }
                    );
                    let session = session_row(row)?;
                    matches.insert(
                        session.key.clone(),
                        (
                            id,
                            SessionMatch {
                                session,
                                matches: count,
                                ordinal,
                                role: row.get(15)?,
                                locator: row.get(16)?,
                                snippet,
                            },
                        ),
                    );
                }
            }
            let total = matches.len();
            let page = matches
                .into_values()
                .skip(offset)
                .take(limit)
                .map(|(_, hit)| hit)
                .collect();
            return Ok((total, page));
        }
        let q = if raw_fts {
            query.to_owned()
        } else {
            query
                .split_whitespace()
                .map(|part| format!("\"{}\"", part.replace('"', "\"\"")))
                .collect::<Vec<_>>()
                .join(" AND ")
        };
        // Rank every match, but build excerpts only for the returned page: snippet() re-reads
        // and re-tokenizes each entry, which dominates the cost of common-word searches.
        let sql = format!(
            "WITH matching AS MATERIALIZED (SELECT m.variant_id,m.ordinal,m.role,m.locator,m.id,bm25(messages_fts) AS score FROM messages_fts JOIN messages m ON m.id=messages_fts.rowid JOIN current_sessions s ON s.id=m.variant_id WHERE messages_fts MATCH ?1 AND (?2 IS NULL OR s.agent=?2) AND (?3 IS NULL OR s.cwd=?3 OR (NOT ?7 AND substr(s.cwd,1,length(?3)+1)=?3||'/')) AND (?4 OR NOT s.is_subagent) AND (?5 OR m.active) AND (?6 OR (m.role IN ('user','assistant','tool') AND m.kind NOT IN ('reasoning','context','compaction')))), ranked AS (SELECT *,row_number() OVER(PARTITION BY variant_id ORDER BY score,ordinal,id) AS position,count(*) OVER(PARTITION BY variant_id) AS hits FROM matching) SELECT {SESSION_COLUMNS},r.ordinal,r.role,r.locator,r.id,r.hits FROM ranked r JOIN current_sessions s ON s.id=r.variant_id WHERE r.position=1 ORDER BY r.score,s.session_key"
        );
        let ranked: Vec<(i64, SessionMatch)> = self
            .conn
            .prepare(&sql)?
            .query_map(
                params![
                    q,
                    filter.agent,
                    filter.cwd,
                    filter.include_subagents,
                    filter.all_branches,
                    filter.include_internal,
                    filter.cwd_exact
                ],
                |r| {
                    Ok((
                        r.get(17)?,
                        SessionMatch {
                            session: session_row(r)?,
                            ordinal: r.get(14)?,
                            role: r.get(15)?,
                            locator: r.get(16)?,
                            snippet: String::new(),
                            matches: r.get::<_, i64>(18)? as usize,
                        },
                    ))
                },
            )?
            .collect::<rusqlite::Result<_>>()
            .context("invalid FTS query or index search failed")?;
        let total = ranked.len();
        let mut excerpt = self.conn.prepare(
            "SELECT substr(snippet(messages_fts,0,'[',']',' … ',32),1,400) FROM messages_fts WHERE messages_fts MATCH ?1 AND rowid=?2",
        )?;
        let page = ranked
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|(id, mut hit)| {
                hit.snippet = excerpt
                    .query_row(params![q, id], |r| r.get(0))
                    .context("invalid FTS query or index search failed")?;
                Ok(hit)
            })
            .collect::<Result<_>>()?;
        Ok((total, page))
    }

    pub fn read(
        &self,
        id: &str,
        filter: &Filter,
        limit: usize,
        offset: usize,
        variant_id: Option<i64>,
    ) -> Result<Transcript> {
        let transaction = self.conn.unchecked_transaction()?;
        let selected = self.resolve(id)?;
        let sql = format!(
            "SELECT {SESSION_COLUMNS} FROM variants s WHERE s.session_key=? ORDER BY s.priority DESC,s.message_count DESC,s.origin"
        );
        let variants: Vec<_> = self
            .conn
            .prepare(&sql)?
            .query_map([&selected.key], session_row)?
            .collect::<rusqlite::Result<_>>()?;
        let session = match variant_id {
            Some(id) => variants
                .iter()
                .find(|v| v.variant_id == id)
                .cloned()
                .context("variant does not belong to this session")?,
            None => selected,
        };
        let condition = "variant_id=?1 AND (?2 OR active) AND (?3 OR (role IN ('user','assistant','tool') AND kind NOT IN ('reasoning','context','compaction')))";
        let (count,entries): (i64,i64) = self.conn.query_row(
            &format!("SELECT count(*),coalesce(sum(max(1,(length(text)+{READ_CHUNK_CHARS}-1)/{READ_CHUNK_CHARS})),0) FROM messages WHERE {condition}"),
            params![
                session.variant_id,
                filter.all_branches,
                filter.include_internal
            ],
            |r| Ok((r.get(0)?,r.get(1)?)),
        )?;
        let sql = format!(
            "WITH RECURSIVE chunks(id,ordinal,start,chars) AS (SELECT id,ordinal,0,length(text) FROM messages WHERE {condition} UNION ALL SELECT id,ordinal,start+{READ_CHUNK_CHARS},chars FROM chunks WHERE start+{READ_CHUNK_CHARS}<chars), page AS (SELECT id,ordinal,start,chars FROM chunks ORDER BY ordinal,id,start LIMIT ?4 OFFSET ?5) SELECT m.ordinal,m.message_id,m.parent_id,m.timestamp,m.role,m.kind,substr(m.text,p.start+1,{READ_CHUNK_CHARS}),m.active,m.locator,p.start,p.chars FROM page p JOIN messages m ON m.id=p.id ORDER BY m.ordinal,m.id,p.start"
        );
        let messages: Vec<_> = self
            .conn
            .prepare(&sql)?
            .query_map(
                params![
                    session.variant_id,
                    filter.all_branches,
                    filter.include_internal,
                    limit as i64,
                    offset as i64
                ],
                |r| {
                    Ok(Message {
                        ordinal: r.get(0)?,
                        id: r.get(1)?,
                        parent_id: r.get(2)?,
                        timestamp: r.get(3)?,
                        role: r.get(4)?,
                        kind: r.get(5)?,
                        text: r.get(6)?,
                        text_offset: r.get::<_, i64>(9)? as usize,
                        total_text_chars: r.get::<_, i64>(10)? as usize,
                        active: r.get(7)?,
                        locator: r.get(8)?,
                    })
                },
            )?
            .collect::<rusqlite::Result<_>>()?;
        transaction.commit()?;
        Ok(Transcript {
            has_more: offset.saturating_add(messages.len()) < entries as usize,
            session,
            variants,
            offset,
            total_messages: count as usize,
            total_entries: entries as usize,
            messages,
        })
    }

    pub fn sources(&self) -> Result<Vec<serde_json::Value>> {
        let mut stmt = self.conn.prepare("SELECT id,path,format,indexed_at,complete,warnings,ignored_records FROM sources ORDER BY path")?;
        Ok(stmt.query_map([],|r| {
            let format: String = r.get(2)?; let warnings: String = r.get(5)?;
            Ok(serde_json::json!({"id":r.get::<_,i64>(0)?,"path":r.get::<_,String>(1)?,"format":serde_json::from_str::<serde_json::Value>(&format).unwrap_or_default(),"indexed_at":r.get::<_,String>(3)?,"complete":r.get::<_,bool>(4)?,"warnings":serde_json::from_str::<serde_json::Value>(&warnings).unwrap_or_default(),"ignored_records":r.get::<_,i64>(6)?}))
        })?.collect::<rusqlite::Result<_>>()?)
    }

    pub fn stats(&self) -> Result<serde_json::Value> {
        let count = |table: &str| -> Result<i64> {
            Ok(self
                .conn
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))?)
        };
        let mut agents = serde_json::Map::new();
        let mut stmt = self.conn.prepare("SELECT agent,count(*),sum(history_only),sum(is_subagent) FROM current_sessions GROUP BY agent")?;
        for row in stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })? {
            let (agent, sessions, history_only, subagents) = row?;
            agents.insert(agent,serde_json::json!({"sessions":sessions,"history_only":history_only,"subagents":subagents}));
        }
        Ok(
            serde_json::json!({"schema_version":1,"sources":count("sources")?,"sessions":count("current_sessions")?,"variants":count("variants")?,"messages":count("messages")?,"agents":agents}),
        )
    }

    pub fn check(&self) -> Result<()> {
        let status: String = self
            .conn
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
        ensure!(status == "ok", "SQLite integrity check: {status}");
        let n: i64 =
            self.conn
                .query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| {
                    r.get(0)
                })?;
        ensure!(n == 0, "{n} foreign key violations");
        self.conn.execute(
            "INSERT INTO messages_fts(messages_fts,rank) VALUES('integrity-check',1)",
            [],
        )?;
        Ok(())
    }
}
