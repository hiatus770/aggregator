use super::{message, text, tool_text};
use crate::model::{Parsed, Session, timestamp};
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    time::Duration,
};

pub fn parse(path: &Path) -> Result<Parsed> {
    let mut db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    db.busy_timeout(Duration::from_secs(5))?;
    // One read transaction includes committed WAL contents and fixes the snapshot across queries.
    let tx = db.transaction()?;
    let origin = path.to_str().context("database path is not UTF-8")?;
    let mut parsed = Parsed::default();
    let mut sessions = tx.prepare("SELECT id, working_directory, model, title, main_chain_id, last_activity_at FROM sessions ORDER BY id")?;
    let mut nodes = tx.prepare("SELECT row_id, node_id, parent_node_id, chat_message, created_at FROM message_nodes WHERE session_id=? ORDER BY node_id")?;
    let mut rows = sessions.query([])?;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let mut s = Session::new("devin", &id, origin, 100);
        s.cwd = row.get(1)?;
        s.model = row.get(2)?;
        s.title = row.get::<_, Option<String>>(3)?.unwrap_or_default();
        let head: Option<i64> = row.get(4)?;
        s.updated_at = timestamp(&Value::from(row.get::<_, i64>(5)?));
        s.native_resume = true;
        let mut parents = HashMap::new();
        let mut nr = nodes.query([&id])?;
        while let Some(node) = nr.next()? {
            let rowid: i64 = node.get(0)?;
            let node_id: i64 = node.get(1)?;
            let parent: Option<i64> = node.get(2)?;
            parents.insert(node_id, parent);
            let raw: String = node.get(3)?;
            let value: Value = serde_json::from_str(&raw)
                .with_context(|| format!("session {id}, node {node_id}"))?;
            let role = value["role"].as_str().unwrap_or("system");
            let ts = value
                .pointer("/metadata/created_at")
                .and_then(timestamp)
                .or_else(|| {
                    node.get::<_, i64>(4)
                        .ok()
                        .and_then(|n| timestamp(&Value::from(n)))
                });
            let locator = format!("row:{rowid}:node:{node_id}");
            let mut add = |kind: &str, body: String| {
                if body.is_empty() {
                    return;
                }
                let mut m = message(
                    s.messages.len() as i64,
                    role,
                    kind,
                    body,
                    ts.clone(),
                    locator.clone(),
                );
                m.id = Some(node_id.to_string());
                m.parent_id = parent.map(|n| n.to_string());
                s.messages.push(m);
            };
            add(
                if role == "tool" {
                    "tool_result"
                } else {
                    "text"
                },
                text(&value["content"]),
            );
            if let Some(calls) = value["tool_calls"].as_array() {
                for call in calls {
                    add("tool_call", tool_text(call));
                }
            }
            if let Some(thinking) = value.get("thinking") {
                add("reasoning", text(thinking));
            }
        }
        let mut active = HashSet::new();
        let mut next = head;
        while let Some(n) = next {
            if !active.insert(n) {
                bail!("cycle in Devin session {id} at node {n}");
            }
            match parents.get(&n) {
                Some(parent) => next = *parent,
                None => {
                    parsed
                        .warnings
                        .push(format!("session {id}: missing parent/head node {n}"));
                    break;
                }
            }
        }
        if head.is_none() && !parents.is_empty() {
            parsed.warnings.push(format!(
                "session {id}: no selected main chain; use --all-branches"
            ));
        }
        for m in &mut s.messages {
            m.active =
                m.id.as_ref()
                    .and_then(|s| s.parse::<i64>().ok())
                    .is_some_and(|id| active.contains(&id));
        }
        s.finish();
        parsed.sessions.push(s);
    }
    drop(rows);
    drop(sessions);
    drop(nodes);
    tx.commit()?;
    Ok(parsed)
}
