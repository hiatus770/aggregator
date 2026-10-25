use super::{bounded_json, jsonl, message, parse_lines, text, tool_text};
use crate::model::{Format, Parsed, Session, string, timestamp};
use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs::File,
    io::{BufRead, BufReader, Read},
    path::Path,
    process::{Command, Stdio},
};

pub fn history<R: BufRead>(reader: R, origin: &str, claude: bool) -> Result<Parsed> {
    let agent = if claude { "claude" } else { "codex" };
    let mut sessions = BTreeMap::new();
    let (incomplete, _) = jsonl(reader, |line, v| {
        let id = string(&v, if claude { "sessionId" } else { "session_id" })
            .context("history entry has no session ID")?;
        let s = sessions.entry(id.clone()).or_insert_with(|| {
            let mut s = Session::new(agent, &id, origin, 10);
            s.history_only = true;
            s
        });
        if let Some(cwd) = string(&v, "project") {
            s.cwd = Some(cwd);
        }
        let body = string(&v, if claude { "display" } else { "text" }).unwrap_or_default();
        let ts = v
            .get(if claude { "timestamp" } else { "ts" })
            .and_then(timestamp);
        if !body.is_empty() {
            s.messages.push(message(
                line as i64,
                "user",
                "text",
                body,
                ts,
                format!("line:{line}"),
            ));
        }
        Ok(())
    })?;
    let mut sessions: Vec<Session> = sessions.into_values().collect();
    for s in &mut sessions {
        s.finish();
    }
    Ok(Parsed {
        sessions,
        incomplete,
        ..Default::default()
    })
}

pub fn atif<R: Read>(reader: R, origin: &str) -> Result<Parsed> {
    let root = bounded_json(reader)?;
    let version = root["schema_version"]
        .as_str()
        .context("ATIF schema_version missing")?;
    ensure!(
        version.starts_with("ATIF-v1."),
        "unsupported ATIF schema version {version}"
    );
    let id = root["session_id"]
        .as_str()
        .context("ATIF session_id missing")?;
    let agent = match root
        .pointer("/agent/name")
        .and_then(Value::as_str)
        .unwrap_or("devin")
    {
        "devin" => "devin",
        "codex" => "codex",
        "claude" | "claude_code" => "claude",
        other => bail!(
            "unsupported ATIF agent {other}; specify an adapter instead of guessing its identity"
        ),
    };
    let mut s = Session::new(agent, id, origin, 60);
    s.model = root
        .pointer("/agent/model_name")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let steps = root["steps"]
        .as_array()
        .context("ATIF steps must be an array")?;
    for step in steps {
        let n = step["step_id"]
            .as_i64()
            .context("ATIF step_id must be an integer")?;
        let role = match step["source"].as_str() {
            Some("agent") => "assistant",
            Some("user") => "user",
            Some("system") => "system",
            _ => bail!("unknown ATIF step source"),
        };
        let ts = step.get("timestamp").and_then(timestamp);
        let mut add = |role: &str, kind: &str, body: String| {
            if !body.is_empty() {
                s.messages.push(message(
                    s.messages.len() as i64,
                    role,
                    kind,
                    body,
                    ts.clone(),
                    format!("step:{n}"),
                ));
            }
        };
        add(role, "text", text(&step["message"]));
        add(role, "reasoning", text(&step["reasoning_content"]));
        if let Some(calls) = step["tool_calls"].as_array() {
            for call in calls {
                add("assistant", "tool_call", tool_text(call));
            }
        }
        if let Some(results) = step
            .pointer("/observation/results")
            .and_then(Value::as_array)
        {
            for result in results {
                add("tool", "tool_result", text(&result["content"]));
            }
        }
    }
    s.finish();
    let mut parsed = Parsed {
        sessions: vec![s],
        ..Default::default()
    };
    if root.get("subagent_trajectories").is_some() {
        parsed.warnings.push("embedded ATIF subagents are not imported in this version; original archive retained at source".into());
    }
    Ok(parsed)
}

pub fn tcode(path: &Path) -> Result<Parsed> {
    let root = bounded_json(File::open(path)?)?;
    let mut parsed = Parsed::default();
    for item in root["sessions"]
        .as_array()
        .context("tcode sessions must be an array")?
    {
        let agent = match item["provider"].as_str() {
            Some("claude_code") => "claude",
            Some("codex") => "codex",
            _ => {
                parsed.ignored_records += 1;
                continue;
            }
        };
        let file_id = item["id"].as_str().context("tcode session lacks id")?;
        ensure!(
            file_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-'),
            "unsafe tcode file ID"
        );
        let id = item
            .pointer("/resume_cursor/session_id")
            .or_else(|| item.pointer("/resume_cursor/thread_id"))
            .and_then(Value::as_str)
            .unwrap_or(file_id);
        let mut s = Session::new(
            agent,
            id,
            &path
                .with_file_name(format!("{file_id}.jsonl"))
                .to_string_lossy(),
            50,
        );
        s.title = string(item, "title").unwrap_or_default();
        s.cwd = string(item, "cwd");
        s.model = string(item, "model");
        let input = match File::open(&s.origin) {
            Ok(f) => f,
            Err(e) => {
                parsed.warnings.push(format!("{}: {e}", s.origin));
                continue;
            }
        };
        let (incomplete, _) = jsonl(BufReader::new(input), |line, v| {
            let e = &v["event"];
            if e["type"] != "item_completed" {
                return Ok(());
            }
            let c = &e["content"];
            let kind = c["kind"].as_str().unwrap_or("unknown");
            let (role, k) = match kind {
                "user_message" => ("user", "text"),
                "agent_message" | "assistant_message" => ("assistant", "text"),
                "reasoning" => ("assistant", "reasoning"),
                "tool_call" | "command_execution" => ("assistant", "tool_call"),
                "tool_result" => ("tool", "tool_result"),
                _ => {
                    parsed.ignored_records += 1;
                    return Ok(());
                }
            };
            let body = if k == "tool_call" {
                tool_text(c)
            } else {
                text(c)
            };
            if !body.is_empty() {
                let mut m = message(
                    line as i64,
                    role,
                    k,
                    body,
                    v.get("ts").and_then(timestamp),
                    format!("line:{line}"),
                );
                m.id = string(e, "id");
                s.messages.push(m);
            }
            if k == "tool_call" {
                let output = text(&c["output"]);
                if !output.is_empty() {
                    s.messages.push(message(
                        line as i64,
                        "tool",
                        "tool_result",
                        output,
                        v.get("ts").and_then(timestamp),
                        format!("line:{line}"),
                    ));
                }
            }
            Ok(())
        })?;
        parsed.incomplete |= incomplete;
        s.finish();
        parsed.sessions.push(s);
    }
    Ok(parsed)
}

/// System tar handles compression/PAX/GNU headers. No member is written to disk.
fn tar_output(path: &Path, member: Option<&str>, limit: u64) -> Result<Vec<u8>> {
    let mut cmd = Command::new("tar");
    cmd.arg(if member.is_some() {
        "--extract"
    } else {
        "--list"
    });
    cmd.arg("--file").arg(path).arg("--quoting-style=literal");
    if let Some(member) = member {
        cmd.arg("--to-stdout").arg("--").arg(member);
    }
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("archive support needs GNU tar and its compression helper")?;
    let mut bytes = vec![];
    let read = child
        .stdout
        .take()
        .context("no tar stdout")?
        .take(limit + 1)
        .read_to_end(&mut bytes);
    if read.is_err() || bytes.len() as u64 > limit {
        let _ = child.kill();
        let _ = child.wait();
        read?;
        bail!("archive output exceeds {limit} bytes");
    }
    let status = child.wait()?;
    ensure!(
        status.success(),
        "tar failed reading {} (exit {status})",
        path.display()
    );
    Ok(bytes)
}

pub fn archive(path: &Path) -> Result<Parsed> {
    let listing = String::from_utf8(tar_output(path, None, 16 * 1024 * 1024)?)?;
    let mut parsed = Parsed::default();
    for member in listing.lines() {
        let clean = member.trim_start_matches("./");
        if !clean.ends_with(".jsonl") {
            continue;
        }
        let format = if clean.contains(".claude/projects/") {
            Format::Claude
        } else if Path::new(clean)
            .file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with("rollout-"))
        {
            Format::Codex
        } else {
            continue;
        };
        ensure!(
            !Path::new(member).is_absolute()
                && !Path::new(member)
                    .components()
                    .any(|c| c == std::path::Component::ParentDir),
            "unsafe archive member {member}"
        );
        let origin = format!("{}::{member}", path.display());
        // Stream each member: a transcript may be larger than an individual record.
        let mut child = Command::new("tar")
            .arg("--extract")
            .arg("--file")
            .arg(path)
            .arg("--to-stdout")
            .arg("--")
            .arg(member)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("could not start tar")?;
        let reader = BufReader::new(child.stdout.take().context("no tar stdout")?);
        let imported = parse_lines(format, reader, &origin);
        if imported.is_err() {
            let _ = child.kill();
        }
        let status = child.wait()?;
        let mut imported = imported?;
        ensure!(status.success(), "tar failed reading member {member}");
        for s in &mut imported.sessions {
            s.priority = 40;
            s.native_resume = false;
        }
        parsed.sessions.extend(imported.sessions);
        parsed.warnings.extend(imported.warnings);
        parsed.incomplete |= imported.incomplete;
        parsed.ignored_records += imported.ignored_records;
    }
    Ok(parsed)
}
