mod claude;
mod codex;
mod devin;
mod interchange;

use crate::model::{Format, Message, Parsed, Source, string};
use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::{
    fs::File,
    io::{BufRead, BufReader, Read},
    path::Path,
};

// Real Codex display events can embed screenshots exceeding 100 MB on one line.
pub const MAX_RECORD_BYTES: u64 = 256 * 1024 * 1024;

/// Reject corrupt complete records. Only an unfinished final write is tolerated.
pub fn jsonl<R: BufRead>(
    mut reader: R,
    mut visit: impl FnMut(u64, Value) -> Result<()>,
) -> Result<(bool, u64)> {
    let mut number = 0;
    let mut line = Vec::new();
    let mut incomplete = false;
    loop {
        line.clear();
        let n = reader
            .by_ref()
            .take(MAX_RECORD_BYTES + 1)
            .read_until(b'\n', &mut line)?;
        if n == 0 {
            break;
        }
        number += 1;
        if n as u64 > MAX_RECORD_BYTES {
            bail!("line {number} exceeds {MAX_RECORD_BYTES} bytes");
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let terminated = line.last() == Some(&b'\n');
        if !terminated {
            incomplete = true;
        }
        match serde_json::from_slice(&line) {
            Ok(v) => visit(number, v).with_context(|| format!("line {number}"))?,
            Err(_) if !terminated => break,
            Err(e) => {
                return Err(e).with_context(|| format!("invalid JSON on complete line {number}"));
            }
        }
    }
    Ok((incomplete, number))
}

pub fn parse(source: &Source) -> Result<Parsed> {
    let origin = source.path.to_str().context("source path is not UTF-8")?;
    let mut result = match source.format {
        Format::DevinDb => devin::parse(&source.path)?,
        Format::Tcode => interchange::tcode(&source.path)?,
        Format::Archive => interchange::archive(&source.path)?,
        Format::Atif => interchange::atif(BufReader::new(File::open(&source.path)?), origin)?,
        _ => parse_lines(
            source.format.clone(),
            BufReader::new(File::open(&source.path)?),
            origin,
        )?,
    };
    for session in &mut result.sessions {
        session.finish();
    }
    Ok(result)
}

pub fn parse_lines<R: BufRead>(format: Format, reader: R, origin: &str) -> Result<Parsed> {
    match format {
        Format::Claude => claude::parse(reader, origin),
        Format::Codex => codex::parse(reader, origin),
        Format::ClaudeHistory | Format::CodexHistory => {
            interchange::history(reader, origin, format == Format::ClaudeHistory)
        }
        _ => bail!("format does not use JSONL"),
    }
}

pub fn bounded_json<R: Read>(reader: R) -> Result<Value> {
    let mut bytes = vec![];
    reader.take(MAX_RECORD_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_RECORD_BYTES {
        bail!("JSON document exceeds {MAX_RECORD_BYTES} bytes");
    }
    Ok(serde_json::from_slice(&bytes)?)
}

/// Extract readable text without indexing binary images or encrypted reasoning.
pub fn text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Array(a) => a
            .iter()
            .map(text)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Object(_) => {
            let t = value.get("type").and_then(Value::as_str).unwrap_or("");
            if t.contains("image") || t.contains("audio") {
                return format!("[{t} attachment]");
            }
            for k in ["text", "content", "output", "thinking", "summary"] {
                if let Some(v) = value.get(k) {
                    return text(v);
                }
            }
            String::new()
        }
        _ => String::new(),
    }
}

pub fn message(
    ordinal: i64,
    role: &str,
    kind: &str,
    body: String,
    timestamp: Option<String>,
    locator: String,
) -> Message {
    let total_text_chars = body.chars().count();
    Message {
        ordinal,
        id: None,
        parent_id: None,
        timestamp,
        role: role.into(),
        kind: kind.into(),
        text: body,
        text_offset: 0,
        total_text_chars,
        active: true,
        locator,
    }
}

pub fn tool_text(v: &Value) -> String {
    let name = string(v, "name")
        .or_else(|| string(v, "function_name"))
        .or_else(|| v.get("function").and_then(|f| string(f, "name")))
        .unwrap_or_default();
    let args = v
        .get("input")
        .or_else(|| v.get("arguments"))
        .or_else(|| v.pointer("/function/arguments"));
    let args = match args {
        Some(Value::String(s)) => s.clone(),
        Some(v) => v.to_string(),
        None => String::new(),
    };
    format!("{name}\n{args}")
}

pub fn stem(origin: &str) -> String {
    Path::new(origin)
        .file_stem()
        .and_then(|p| p.to_str())
        .unwrap_or("unknown")
        .into()
}
