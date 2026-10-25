use super::{jsonl, message, stem, text, tool_text};
use crate::model::{Parsed, Session, string};
use anyhow::Result;
use std::{
    collections::{HashMap, HashSet},
    io::BufRead,
};

pub fn parse<R: BufRead>(reader: R, origin: &str) -> Result<Parsed> {
    let mut result = Parsed::default();
    let file_id = stem(origin);
    let mut session = Session::new("claude", &file_id, origin, 100);
    session.native_resume = !origin.contains("::");
    let child = origin.contains("/subagents/");
    let mut parents = HashMap::new();
    let mut leaf = None;
    let (incomplete, _) = jsonl(reader, |line, v| {
        if let Some(id) = string(&v, "sessionId").or_else(|| string(&v, "session_id")) {
            session.native_id = id;
        }
        if let Some(cwd) = string(&v, "cwd") {
            session.cwd = Some(cwd);
        }
        if let Some(id) = string(&v, "uuid") {
            parents.insert(id.clone(), string(&v, "parentUuid"));
            // Older logs can append inline sidechains after the main assistant response.
            if child || v["isSidechain"].as_bool() != Some(true) {
                leaf = Some(id);
            }
        }
        if v["type"] == "last-prompt"
            && let Some(selected) = string(&v, "leafUuid")
        {
            leaf = Some(selected);
        }
        match v.get("type").and_then(|v| v.as_str()).unwrap_or("") {
            "ai-title" => {
                if let Some(title) = string(&v, "aiTitle") {
                    session.title = title;
                }
            }
            "fork-context-ref" => session.parent_session = string(&v, "parentSessionId"),
            "user" | "assistant" => {
                let m = &v["message"];
                if let Some(model) = string(m, "model") {
                    session.model = Some(model);
                }
                let role = m
                    .get("role")
                    .and_then(|x| x.as_str())
                    .unwrap_or_else(|| v["type"].as_str().unwrap_or("user"));
                let blocks = match &m["content"] {
                    serde_json::Value::Array(a) => a.clone(),
                    x => vec![x.clone()],
                };
                for (block, value) in blocks.iter().enumerate() {
                    let t = value.get("type").and_then(|x| x.as_str()).unwrap_or("text");
                    let (role, kind, body) = match t {
                        "tool_use" => ("assistant", "tool_call", tool_text(value)),
                        "tool_result" => ("tool", "tool_result", text(&value["content"])),
                        "thinking" => ("assistant", "reasoning", text(value)),
                        _ => (
                            role,
                            if v["isMeta"].as_bool() == Some(true) {
                                "context"
                            } else {
                                "text"
                            },
                            text(value),
                        ),
                    };
                    if body.is_empty() {
                        continue;
                    }
                    let mut msg = message(
                        session.messages.len() as i64,
                        role,
                        kind,
                        body,
                        string(&v, "timestamp"),
                        format!("line:{line}:block:{block}"),
                    );
                    msg.id = string(&v, "uuid");
                    msg.parent_id = string(&v, "parentUuid");
                    session.messages.push(msg);
                }
            }
            _ => result.ignored_records += 1,
        }
        Ok(())
    })?;
    let mut active = HashSet::new();
    let mut cursor = leaf;
    while let Some(id) = cursor {
        if !active.insert(id.clone()) {
            result
                .warnings
                .push("cycle in Claude parent links; active chain stopped".into());
            break;
        }
        cursor = parents.get(&id).cloned().flatten();
    }
    for msg in &mut session.messages {
        msg.active = msg.id.as_ref().is_none_or(|id| active.contains(id));
    }
    session.key = format!("claude:{}", session.native_id);
    if child {
        session.key.push_str(&format!(":{file_id}"));
        session.parent_session = Some(session.native_id.clone());
        session.is_subagent = true;
        session.native_resume = false;
    }
    session.finish();
    result.incomplete = incomplete;
    if incomplete {
        result
            .warnings
            .push("incomplete final line; source will be retried".into());
    }
    result.sessions.push(session);
    Ok(result)
}
