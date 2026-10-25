use super::{jsonl, message, text, tool_text};
use crate::model::{Parsed, Session, string};
use anyhow::{Result, bail};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    io::BufRead,
};

pub fn parse<R: BufRead>(reader: R, origin: &str) -> Result<Parsed> {
    let mut result = Parsed::default();
    let mut session = Session::new("codex", "", origin, 100);
    let mut fallback = vec![];
    let mut protocol_roles = HashSet::new();
    let mut seen = HashMap::<(String, String), usize>::new();
    let (incomplete, _) = jsonl(reader, |line, v| {
        let p = &v["payload"];
        let outer = v["type"].as_str().unwrap_or("");
        let subtype = p["type"].as_str().unwrap_or("");
        let ts = string(&v, "timestamp");
        match outer {
            "session_meta" => {
                // Forked histories can contain several headers. The first is this file's identity.
                if session.native_id.is_empty() {
                    session.native_id = string(p, "id")
                        .or_else(|| string(p, "session_id"))
                        .unwrap_or_default();
                    session.cwd = string(p, "cwd");
                    session.parent_session = p
                        .pointer("/source/subagent/thread_spawn/parent_thread_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    session.is_subagent = p["source"].get("subagent").is_some();
                    session.native_resume = !session.is_subagent && !origin.contains("::");
                }
            }
            "turn_context" => {
                if let Some(cwd) = string(p, "cwd") {
                    session.cwd = Some(cwd);
                }
                if let Some(model) = string(p, "model") {
                    session.model = Some(model);
                }
            }
            "response_item" => {
                let id = string(p, "id");
                let (role, kind, body) = match subtype {
                    "message" => {
                        let role = p["role"].as_str().unwrap_or("assistant");
                        (role, "text", text(&p["content"]))
                    }
                    "agent_message" => (
                        "assistant",
                        "text",
                        string(p, "message").unwrap_or_else(|| text(&p["content"])),
                    ),
                    "function_call" | "custom_tool_call" => {
                        ("assistant", "tool_call", tool_text(p))
                    }
                    "function_call_output" | "custom_tool_call_output" => {
                        ("tool", "tool_result", text(&p["output"]))
                    }
                    "reasoning" => ("assistant", "reasoning", text(&p["summary"])),
                    "compaction" => ("system", "compaction", text(&p["summary"])),
                    _ => {
                        result.ignored_records += 1;
                        return Ok(());
                    }
                };
                if !body.is_empty() {
                    if kind == "text" && (role == "user" || role == "assistant") {
                        protocol_roles.insert(role.to_owned());
                    }
                    let mut m = message(line as i64, role, kind, body, ts, format!("line:{line}"));
                    m.id = id.clone().or_else(|| string(p, "call_id"));
                    if let Some(id) = id {
                        let key = (subtype.to_owned(), id);
                        if let Some(position) = seen.get(&key) {
                            m.ordinal = session.messages[*position].ordinal;
                            session.messages[*position] = m;
                        } else {
                            seen.insert(key, session.messages.len());
                            session.messages.push(m);
                        }
                    } else {
                        session.messages.push(m);
                    }
                }
            }
            "event_msg" => match subtype {
                "user_message" | "agent_message" => {
                    let body = string(p, "message").unwrap_or_default();
                    let role = if subtype == "user_message" {
                        "user"
                    } else {
                        "assistant"
                    };
                    fallback.push(message(
                        line as i64,
                        role,
                        "text",
                        body,
                        ts,
                        format!("line:{line}"),
                    ));
                }
                "thread_settings_applied" => {
                    if let Some(model) = p.pointer("/thread_settings/model").and_then(Value::as_str)
                    {
                        session.model = Some(model.into());
                    }
                }
                _ => result.ignored_records += 1,
            },
            "compacted" => {
                if let Some(body) = string(p, "message") {
                    session.messages.push(message(
                        line as i64,
                        "system",
                        "compaction",
                        body,
                        ts,
                        format!("line:{line}"),
                    ));
                }
            }
            _ => result.ignored_records += 1,
        }
        Ok(())
    })?;
    if session.native_id.is_empty() {
        bail!("Codex rollout is missing a session_meta ID");
    }
    session.messages.extend(
        fallback
            .into_iter()
            .filter(|m| !protocol_roles.contains(&m.role)),
    );
    session.messages.sort_by_key(|m| m.ordinal);
    session.key = format!("codex:{}", session.native_id);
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
