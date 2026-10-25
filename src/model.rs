use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Format {
    Claude,
    Codex,
    DevinDb,
    Atif,
    Tcode,
    ClaudeHistory,
    CodexHistory,
    Archive,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Source {
    pub format: Format,
    pub path: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub ordinal: i64,
    pub id: Option<String>,
    pub parent_id: Option<String>,
    pub timestamp: Option<String>,
    pub role: String,
    pub kind: String,
    pub text: String,
    /// Unicode scalar offset within the source entry (read pages split long entries).
    #[serde(default)]
    pub text_offset: usize,
    #[serde(default)]
    pub total_text_chars: usize,
    pub active: bool,
    /// Line number, database row ID, or ATIF step ID; never a generated citation.
    pub locator: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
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
    /// Only true for an original, locally available, supported native store.
    pub native_resume: bool,
    pub priority: i64,
    pub origin: String,
    pub messages: Vec<Message>,
}

impl Session {
    pub fn new(agent: &str, id: &str, origin: &str, priority: i64) -> Self {
        Self {
            key: format!("{agent}:{id}"),
            agent: agent.into(),
            native_id: id.into(),
            title: String::new(),
            cwd: None,
            model: None,
            updated_at: None,
            parent_session: None,
            is_subagent: false,
            history_only: false,
            native_resume: false,
            priority,
            origin: origin.into(),
            messages: vec![],
        }
    }

    pub fn finish(&mut self) {
        if self.title.is_empty() {
            self.title = self
                .messages
                .iter()
                .find(|m| m.role == "user" && m.active && useful_request(&m.text))
                .map(|m| {
                    m.text
                        .trim()
                        .lines()
                        .next()
                        .unwrap_or("")
                        .chars()
                        .take(120)
                        .collect()
                })
                .unwrap_or_else(|| self.native_id.clone());
        }
        if self.updated_at.is_none() {
            self.updated_at = self
                .messages
                .iter()
                .filter_map(|m| m.timestamp.clone())
                .max();
        }
    }
}

fn useful_request(text: &str) -> bool {
    let text = text.trim();
    !text.is_empty()
        && ![
            "<environment_context>",
            "# AGENTS.md instructions",
            "<INSTRUCTIONS>",
            "<permissions",
            "<user_instructions>",
            "<system-reminder>",
        ]
        .iter()
        .any(|prefix| text.starts_with(prefix))
}

#[derive(Debug, Default, Serialize)]
pub struct Parsed {
    pub sessions: Vec<Session>,
    pub warnings: Vec<String>,
    pub ignored_records: u64,
    /// An unterminated trailing record must be retried even if mtime stays the same.
    pub incomplete: bool,
}

pub fn string(v: &serde_json::Value, key: &str) -> Option<String> {
    v.get(key).and_then(|v| v.as_str()).map(str::to_owned)
}

pub fn timestamp(v: &serde_json::Value) -> Option<String> {
    if let Some(s) = v.as_str() {
        return Some(s.into());
    }
    let n = v.as_i64()?;
    let ms = if n.abs() < 100_000_000_000 {
        n.checked_mul(1000)?
    } else {
        n
    };
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}
