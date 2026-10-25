use agent_sessions::{
    index,
    model::{Format, Source},
    picker,
    resume::{self, ResumeOptions},
    store::{Filter, Store},
};
use serde_json::json;
use std::{fs, io::Cursor, path::Path};
use tempfile::TempDir;

fn fixture(root: &Path, count: usize) -> Store {
    let mut store = Store::open(&root.join("index.sqlite")).unwrap();
    let dir = root.join("codex/sessions");
    fs::create_dir_all(&dir).unwrap();
    let mut sources = vec![];
    for i in 0..count {
        let values = [
            json!({"type":"session_meta","payload":{"id":format!("codex-{i:02}"),"cwd":root.to_string_lossy(),"source":"cli"}}),
            json!({"type":"response_item","timestamp":format!("2026-10-19T12:00:{i:02}Z"),"payload":{"type":"message","id":"user","role":"user","content":[{"type":"input_text","text":format!("request_{i:02}: improve the clipboard handler")} ]}}),
        ];
        let path = dir.join(format!("rollout-{i:02}.jsonl"));
        fs::write(
            &path,
            values.iter().map(|v| format!("{v}\n")).collect::<String>(),
        )
        .unwrap();
        sources.push(Source {
            format: Format::Codex,
            path,
        });
    }
    assert_eq!(index::index(&mut store, &sources, false, false).failed, 0);
    store
}

#[test]
fn browser_pages_recent_sessions_and_selects_the_number_on_the_current_page() {
    let temp = TempDir::new().unwrap();
    let store = fixture(temp.path(), 12);
    let mut output = vec![];
    let selected = picker::browse(&store, None, &mut Cursor::new("n\n2\n"), &mut output)
        .unwrap()
        .unwrap();
    assert_eq!(selected.key, "codex:codex-00");
    let output = String::from_utf8(output).unwrap();
    assert!(output.contains("page 2"));
    assert!(output.contains("request_11"));
}

#[test]
fn browser_supports_preview_back_and_resume_without_losing_selection() {
    let temp = TempDir::new().unwrap();
    let store = fixture(temp.path(), 2);
    let mut output = vec![];
    let selected = picker::browse(
        &store,
        None,
        &mut Cursor::new("v 1\nb\nv 2\nr\n"),
        &mut output,
    )
    .unwrap()
    .unwrap();
    assert_eq!(selected.key, "codex:codex-00");
    assert!(
        String::from_utf8(output)
            .unwrap()
            .contains("Transcript page 1")
    );
}

#[test]
fn browser_filter_invalid_regex_and_out_of_range_input_are_recoverable() {
    let temp = TempDir::new().unwrap();
    let store = fixture(temp.path(), 12);
    let mut output = vec![];
    let selected = picker::browse(
        &store,
        None,
        &mut Cursor::new("/[\n99\n/request_03\n1\n"),
        &mut output,
    )
    .unwrap()
    .unwrap();
    assert_eq!(selected.key, "codex:codex-03");
    let output = String::from_utf8(output).unwrap();
    assert!(output.contains("Search error"));
    assert!(output.contains("1 matching sessions"));
}

#[test]
fn browser_no_matches_can_clear_filter_and_eof_or_quit_cancels() {
    let temp = TempDir::new().unwrap();
    let store = fixture(temp.path(), 1);
    let mut output = vec![];
    assert!(
        picker::browse(&store, None, &mut Cursor::new("q\n"), &mut output)
            .unwrap()
            .is_none()
    );
    assert!(
        picker::browse(&store, None, &mut Cursor::new(""), &mut output)
            .unwrap()
            .is_none()
    );
    let selected = picker::browse(
        &store,
        None,
        &mut Cursor::new("/no_such_session\n/\n1\n"),
        &mut output,
    )
    .unwrap()
    .unwrap();
    assert_eq!(selected.native_id, "codex-00");
}

#[test]
fn provider_menu_supports_each_agent_names_default_and_cancel() {
    let temp = TempDir::new().unwrap();
    let store = fixture(temp.path(), 1);
    let session = store.resolve("codex:codex-00").unwrap();
    for (input, expected) in [
        ("1\n", Some("claude")),
        ("2\n", Some("codex")),
        ("3\n", Some("devin")),
        ("claude\n", Some("claude")),
        ("\n", Some("codex")),
        ("q\n", None),
        ("", None),
        ("bad\n3\n", Some("devin")),
    ] {
        let chosen = picker::provider(&session, &mut Cursor::new(input), &mut vec![]).unwrap();
        assert_eq!(chosen.as_deref(), expected);
    }
}

#[test]
fn codex_picker_selection_to_claude_creates_context_instead_of_a_foreign_native_log() {
    let temp = TempDir::new().unwrap();
    let store = fixture(temp.path(), 1);
    let selected = picker::browse(&store, None, &mut Cursor::new("1\n"), &mut vec![])
        .unwrap()
        .unwrap();
    let agent = picker::provider(&selected, &mut Cursor::new("1\n"), &mut vec![])
        .unwrap()
        .unwrap();
    let plan = resume::plan(
        &store,
        &temp.path().join("index.sqlite"),
        &selected.key,
        ResumeOptions {
            agent: Some(&agent),
            cwd: None,
            model: None,
            prompt: None,
            force_handoff: false,
            max_bytes: 4096,
        },
    )
    .unwrap();
    assert_eq!(plan.mode, "handoff");
    assert_eq!(plan.command.program, "claude");
    assert!(!plan.command.args.iter().any(|a| a == "--resume"));
    assert!(!temp.path().join(".claude").exists());
    let packet = fs::read_to_string(plan.context_file.unwrap()).unwrap();
    assert!(packet.contains("request_00"));
}

#[test]
fn claude_to_codex_uses_normalized_content_and_keeps_original_log_intact() {
    let temp = TempDir::new().unwrap();
    let mut store = fixture(temp.path(), 0);
    let dir = temp.path().join(".claude/projects/p");
    fs::create_dir_all(&dir).unwrap();
    let raw = format!(
        "{}\n",
        json!({"type":"user","uuid":"u1","sessionId":"claude-one","cwd":temp.path().to_string_lossy(),"message":{"role":"user","content":[{"type":"text","text":"Claude-specific block: keep this context"}]}})
    );
    let path = dir.join("claude-one.jsonl");
    fs::write(&path, &raw).unwrap();
    assert_eq!(
        index::index(
            &mut store,
            &[Source {
                format: Format::Claude,
                path: path.clone()
            }],
            false,
            false
        )
        .failed,
        0
    );
    let selected = store.list(&Filter::default(), 1, 0).unwrap().pop().unwrap();
    let agent = picker::provider(&selected, &mut Cursor::new("2\n"), &mut vec![])
        .unwrap()
        .unwrap();
    let plan = resume::plan(
        &store,
        &temp.path().join("index.sqlite"),
        &selected.key,
        ResumeOptions {
            agent: Some(&agent),
            cwd: None,
            model: None,
            prompt: None,
            force_handoff: false,
            max_bytes: 4096,
        },
    )
    .unwrap();
    assert_eq!(plan.mode, "handoff");
    assert_eq!(plan.command.program, "codex");
    assert!(!plan.command.args.iter().any(|a| a == "resume"));
    assert_eq!(fs::read_to_string(path).unwrap(), raw);
    assert!(
        fs::read_to_string(plan.context_file.unwrap())
            .unwrap()
            .contains("Claude-specific block")
    );
}

#[test]
fn local_browser_keeps_directory_scope_when_searching_and_clearing() {
    let temp = TempDir::new().unwrap();
    let store = fixture(temp.path(), 4);
    store
        .conn
        .execute(
            "UPDATE variants SET cwd=cwd||'/child' WHERE native_id='codex-03'",
            [],
        )
        .unwrap();
    store
        .conn
        .execute(
            "UPDATE variants SET cwd=cwd||'-sibling' WHERE native_id='codex-02'",
            [],
        )
        .unwrap();
    store
        .conn
        .execute(
            "UPDATE variants SET cwd=NULL WHERE native_id='codex-01'",
            [],
        )
        .unwrap();
    let filter = Filter {
        cwd: Some(temp.path().to_string_lossy().into_owned()),
        cwd_exact: true,
        ..Default::default()
    };
    let mut output = Vec::new();
    let selected = picker::browse_filtered(
        &store,
        None,
        &filter,
        &mut Cursor::new("/clipboard\n/\n1\n"),
        &mut output,
    )
    .unwrap()
    .unwrap();
    assert_eq!(selected.native_id, "codex-00");
    let output = String::from_utf8(output).unwrap();
    assert!(!output.contains("request_03"));
    assert!(!output.contains("request_02"));
    assert!(!output.contains("request_01"));
    assert!(output.contains("1 matching sessions"));
    let empty = Filter {
        cwd: Some(temp.path().join("elsewhere").to_string_lossy().into_owned()),
        cwd_exact: true,
        ..Default::default()
    };
    let err = picker::browse_filtered(&store, None, &empty, &mut Cursor::new(""), &mut Vec::new())
        .unwrap_err();
    assert!(err.to_string().contains("current directory"));
}
