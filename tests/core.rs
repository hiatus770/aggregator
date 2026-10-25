use agent_sessions::{
    discover, index,
    model::{Format, Parsed, Session, Source},
    parse,
    resume::{self, ResumeOptions},
    store::{Filter, Store},
};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::{
    fs,
    io::Cursor,
    path::{Path, PathBuf},
    process::Command,
};
use tempfile::TempDir;

fn lines(values: &[Value]) -> String {
    values.iter().map(|v| format!("{v}\n")).collect()
}

fn codex(id: &str, body: &str) -> String {
    lines(&[
        json!({"type":"session_meta","payload":{"id":id,"cwd":"/work","source":"cli"}}),
        json!({"type":"response_item","timestamp":"2026-10-19T01:00:00Z","payload":{"type":"message","id":"m1","role":"user","content":[{"type":"input_text","text":body}]}}),
    ])
}

fn source(dir: &Path, name: &str, data: &str, format: Format) -> Source {
    let path = dir.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, data).unwrap();
    Source { format, path }
}

fn store(dir: &Path) -> Store {
    Store::open(&dir.join("index.sqlite")).unwrap()
}

#[test]
fn malformed_middle_record_is_an_error_but_partial_tail_is_retryable() {
    let mut bytes = codex("one", "hello");
    bytes.push_str("{\"type\":");
    let parsed =
        parse::parse_lines(Format::Codex, Cursor::new(&bytes), "rollout-one.jsonl").unwrap();
    assert!(parsed.incomplete);
    assert_eq!(parsed.sessions[0].messages.len(), 1);
    bytes.push('\n');
    assert!(parse::parse_lines(Format::Codex, Cursor::new(bytes), "rollout-one.jsonl").is_err());
}

#[test]
fn codex_protocol_and_display_events_are_not_double_counted() {
    let mut raw = codex("one", "needle");
    raw.push_str(&lines(&[
        json!({"type":"event_msg","payload":{"type":"user_message","message":"needle"}}),
        json!({"type":"event_msg","payload":{"type":"item_completed","item":{"type":"userMessage","content":[{"type":"text","text":"needle"}]}}}),
        json!({"type":"session_meta","payload":{"id":"copied-parent"}}),
        json!({"type":"new_future_record","payload":{"secret":"not displayed"}}),
    ]));
    let parsed = parse::parse_lines(Format::Codex, Cursor::new(raw), "rollout.jsonl").unwrap();
    assert_eq!(parsed.sessions[0].native_id, "one");
    assert_eq!(parsed.sessions[0].messages.len(), 1);
    assert!(parsed.ignored_records >= 2);
}

#[test]
fn codex_display_only_legacy_transcript_remains_readable() {
    let raw = lines(&[
        json!({"type":"session_meta","payload":{"id":"old"}}),
        json!({"type":"event_msg","payload":{"type":"user_message","message":"old question"}}),
        json!({"type":"event_msg","payload":{"type":"agent_message","message":"old answer"}}),
    ]);
    let parsed = parse::parse_lines(Format::Codex, Cursor::new(raw), "rollout.jsonl").unwrap();
    assert_eq!(parsed.sessions[0].messages.len(), 2);
}

#[test]
fn claude_selects_latest_parent_chain_and_keeps_tools_and_unknown_records() {
    let raw = lines(&[
        json!({"type":"user","uuid":"a","parentUuid":null,"sessionId":"s","message":{"role":"user","content":"question"}}),
        json!({"type":"assistant","uuid":"b","parentUuid":"a","message":{"content":[{"type":"text","text":"abandoned"}]}}),
        json!({"type":"assistant","uuid":"c","parentUuid":"a","message":{"content":[{"type":"tool_use","name":"read_file","input":{"path":"notes.md"}}]}}),
        json!({"type":"user","uuid":"d","parentUuid":"c","message":{"content":[{"type":"tool_result","content":"the result"}]}}),
        json!({"type":"future_record","foo":true}),
    ]);
    let parsed = parse::parse_lines(
        Format::Claude,
        Cursor::new(raw),
        "/home/x/.claude/projects/p/s.jsonl",
    )
    .unwrap();
    let s = &parsed.sessions[0];
    assert_eq!(s.key, "claude:s");
    assert!(s.native_resume);
    assert!(
        !s.messages
            .iter()
            .find(|m| m.text == "abandoned")
            .unwrap()
            .active
    );
    assert_eq!(s.messages.iter().filter(|m| m.active).count(), 3);
    assert_eq!(s.messages.last().unwrap().role, "tool");
}

#[test]
fn claude_subagent_identity_is_separate_from_parent() {
    let raw = lines(&[
        json!({"type":"user","sessionId":"parent","uuid":"a","message":{"content":"child"}}),
    ]);
    let p = parse::parse_lines(
        Format::Claude,
        Cursor::new(raw),
        "/home/x/.claude/projects/p/parent/subagents/agent-child.jsonl",
    )
    .unwrap();
    let s = &p.sessions[0];
    assert_eq!(s.key, "claude:parent:agent-child");
    assert!(s.is_subagent);
    assert!(!s.native_resume);
}

#[test]
fn claude_inline_sidechains_do_not_replace_the_main_leaf() {
    let raw = lines(&[
        json!({"type":"user","sessionId":"s","uuid":"a","message":{"content":"request"}}),
        json!({"type":"assistant","uuid":"b","parentUuid":"a","message":{"content":"main answer"}}),
        json!({"type":"assistant","isSidechain":true,"uuid":"c","parentUuid":"a","message":{"content":"child answer"}}),
    ]);
    let p = parse::parse_lines(Format::Claude, Cursor::new(raw), "s.jsonl").unwrap();
    assert!(p.sessions[0].messages[1].active);
    assert!(!p.sessions[0].messages[2].active);
}

fn devin_fixture(path: &Path) -> Connection {
    let c = Connection::open(path).unwrap();
    c.execute_batch("PRAGMA journal_mode=WAL;
        CREATE TABLE sessions(id TEXT,working_directory TEXT,model TEXT,title TEXT,main_chain_id INTEGER,last_activity_at INTEGER);
        CREATE TABLE message_nodes(row_id INTEGER PRIMARY KEY,node_id INTEGER,parent_node_id INTEGER,session_id TEXT,chat_message TEXT,created_at INTEGER);
        INSERT INTO sessions VALUES('devin-one','/work','model','Example',3,1790000000);").unwrap();
    for (node, parent, body, role) in [
        (1, None, "question", "user"),
        (2, Some(1), "obsolete branch", "assistant"),
        (3, Some(1), "selected answer", "assistant"),
    ] {
        c.execute("INSERT INTO message_nodes(node_id,parent_node_id,session_id,chat_message,created_at) VALUES(?,?,'devin-one',?,1790000000)",params![node,parent,json!({"message_id":format!("m{node}"),"role":role,"content":body}).to_string()]).unwrap();
    }
    c
}

#[test]
fn devin_reads_committed_wal_and_selected_chain_without_source_writes() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("sessions.db");
    let writer = devin_fixture(&path);
    let source = Source {
        format: Format::DevinDb,
        path: path.clone(),
    };
    let before = index::digest(&source).unwrap();
    let p = parse::parse(&source).unwrap();
    assert_eq!(p.sessions.len(), 1);
    let s = &p.sessions[0];
    assert_eq!(s.messages.len(), 3);
    assert_eq!(s.messages.iter().filter(|m| m.active).count(), 2);
    assert!(!s.messages[1].active);
    assert_eq!(before, index::digest(&source).unwrap());
    drop(writer);
}

#[test]
fn devin_parent_cycle_is_reported() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("sessions.db");
    let c = devin_fixture(&path);
    c.execute(
        "UPDATE message_nodes SET parent_node_id=3 WHERE node_id=1",
        [],
    )
    .unwrap();
    let result = parse::parse(&Source {
        format: Format::DevinDb,
        path,
    });
    assert!(format!("{:#}", result.unwrap_err()).contains("cycle"));
}

#[test]
fn canonical_variants_prevent_duplicate_search_results() {
    let dir = TempDir::new().unwrap();
    let mut db = store(dir.path());
    let a = source(
        dir.path(),
        "native.jsonl",
        &codex("one", "needle twice needle"),
        Format::Codex,
    );
    let h = source(
        dir.path(),
        "history.jsonl",
        &lines(&[
            json!({"session_id":"one","text":"needle history"}),
            json!({"session_id":"only-history","text":"needle lost transcript"}),
        ]),
        Format::CodexHistory,
    );
    let report = index::index(&mut db, &[a, h], false, false);
    assert_eq!(report.failed, 0);
    let hits = db
        .search_sessions("needle", false, false, &Filter::default())
        .unwrap();
    assert_eq!(hits.len(), 2);
    let native = hits.iter().find(|h| h.session.native_id == "one").unwrap();
    assert!(!native.session.history_only);
    assert_eq!(native.matches, 1);
    assert!(
        hits.iter()
            .find(|h| h.session.native_id == "only-history")
            .unwrap()
            .session
            .history_only
    );
    let t = db
        .read("codex:one", &Filter::default(), 1, 0, None)
        .unwrap();
    assert_eq!(t.variants.len(), 2);
    db.check().unwrap();
}

#[test]
fn search_groups_matching_entries_and_regex_preserves_unicode() {
    let dir = TempDir::new().unwrap();
    let mut db = store(dir.path());
    let mut raw = codex("one", "héllo wayland");
    raw.push_str(&lines(&[json!({"type":"response_item","payload":{"type":"message","id":"m2","role":"assistant","content":[{"type":"output_text","text":"héllo clipboard"}]}})]));
    let s = source(dir.path(), "rollout.jsonl", &raw, Format::Codex);
    assert_eq!(index::index(&mut db, &[s], false, false).failed, 0);
    for regex in [false, true] {
        let hits = db
            .search_sessions("héllo", regex, false, &Filter::default())
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].matches, 2);
    }
    assert_eq!(
        db.search_sessions("wayland|clipboard", true, false, &Filter::default())
            .unwrap()[0]
            .matches,
        2
    );
    assert!(
        db.search_sessions("[", true, false, &Filter::default())
            .is_err()
    );
    assert!(
        db.search_sessions(" \t", false, false, &Filter::default())
            .is_err()
    );
}

#[test]
fn fts_treats_default_input_as_literal_not_query_syntax() {
    let dir = TempDir::new().unwrap();
    let mut db = store(dir.path());
    let s = source(
        dir.path(),
        "rollout.jsonl",
        &codex("one", "SELECT title from notes.md"),
        Format::Codex,
    );
    index::index(&mut db, &[s], false, false);
    assert_eq!(
        db.search_sessions("notes.md", false, false, &Filter::default())
            .unwrap()
            .len(),
        1
    );
    assert!(
        db.search_sessions("' OR 1=1 --", false, false, &Filter::default())
            .is_ok()
    );
    assert!(
        db.search_sessions("\"", false, true, &Filter::default())
            .is_err()
    );
}

#[test]
fn reindex_replaces_fts_and_corrupt_source_keeps_last_good_snapshot() {
    let dir = TempDir::new().unwrap();
    let mut db = store(dir.path());
    let s = source(
        dir.path(),
        "rollout.jsonl",
        &codex("one", "oldword"),
        Format::Codex,
    );
    assert_eq!(
        index::index(&mut db, std::slice::from_ref(&s), false, false).indexed,
        1
    );
    assert_eq!(
        index::index(&mut db, std::slice::from_ref(&s), false, false).unchanged,
        1
    );
    fs::write(&s.path, codex("one", "replacementword")).unwrap();
    assert_eq!(
        index::index(&mut db, std::slice::from_ref(&s), false, false).indexed,
        1
    );
    assert!(
        db.search_sessions("oldword", false, false, &Filter::default())
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        db.search_sessions("replacementword", false, false, &Filter::default())
            .unwrap()
            .len(),
        1
    );
    fs::write(&s.path, "{invalid}\n").unwrap();
    assert_eq!(index::index(&mut db, &[s], false, false).failed, 1);
    assert_eq!(
        db.search_sessions("replacementword", false, false, &Filter::default())
            .unwrap()
            .len(),
        1
    );
    db.check().unwrap();
}

#[test]
fn source_replacement_rolls_back_on_duplicate_session_keys() {
    let dir = TempDir::new().unwrap();
    let mut db = store(dir.path());
    let s = source(
        dir.path(),
        "rollout.jsonl",
        &codex("one", "survivor"),
        Format::Codex,
    );
    index::index(&mut db, std::slice::from_ref(&s), false, false);
    let mut p = parse::parse(&s).unwrap();
    p.sessions.push(p.sessions[0].clone());
    assert!(db.replace(&s, "new", "new", &p).is_err());
    assert_eq!(
        db.search_sessions("survivor", false, false, &Filter::default())
            .unwrap()
            .len(),
        1
    );
    db.check().unwrap();
}

#[test]
fn existing_unrelated_database_is_never_modified() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("sessions.db");
    let c = Connection::open(&path).unwrap();
    c.execute("CREATE TABLE important(value TEXT)", []).unwrap();
    drop(c);
    let before = fs::read(&path).unwrap();
    assert!(Store::open(&path).is_err());
    assert_eq!(before, fs::read(&path).unwrap());
}

#[test]
fn visibility_filters_keep_inactive_branches_and_reasoning_opt_in() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("sessions.db");
    let _c = devin_fixture(&path);
    let mut db = store(dir.path());
    index::index(
        &mut db,
        &[Source {
            format: Format::DevinDb,
            path,
        }],
        false,
        false,
    );
    assert!(
        db.search_sessions("obsolete", false, false, &Filter::default())
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        db.search_sessions(
            "obsolete",
            false,
            false,
            &Filter {
                all_branches: true,
                ..Default::default()
            }
        )
        .unwrap()
        .len(),
        1
    );
    let first = db
        .read("devin:devin-one", &Filter::default(), 1, 0, None)
        .unwrap();
    assert!(first.has_more);
    assert_eq!(first.total_messages, 2);
    let second = db
        .read("devin:devin-one", &Filter::default(), 1, 1, None)
        .unwrap();
    assert!(!second.has_more);
    assert_ne!(first.messages[0].ordinal, second.messages[0].ordinal);
}

#[test]
fn tcode_import_survives_missing_original_and_reindexes_changed_transcript() {
    let dir = TempDir::new().unwrap();
    let idx=source(dir.path(),"sessions.json",&json!({"sessions":[{"id":"t1","provider":"claude_code","title":"Imported","resume_cursor":{"session_id":"lost"}}]}).to_string(),Format::Tcode);
    let transcript = dir.path().join("t1.jsonl");
    fs::write(&transcript,lines(&[json!({"event":{"type":"item_completed","content":{"kind":"assistant_message","text":"oldimport"}}})])).unwrap();
    let mut db = store(dir.path());
    assert_eq!(
        index::index(&mut db, std::slice::from_ref(&idx), false, false).indexed,
        1
    );
    assert!(!db.resolve("claude:lost").unwrap().native_resume);
    fs::write(transcript,lines(&[json!({"event":{"type":"item_completed","content":{"kind":"assistant_message","text":"newimport and longer"}}})])).unwrap();
    assert_eq!(index::index(&mut db, &[idx], false, false).indexed, 1);
    assert_eq!(
        db.search_sessions("newimport", false, false, &Filter::default())
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn discovery_finds_isolated_profiles_and_deduplicates_explicit_sources() {
    let dir = TempDir::new().unwrap();
    let a = source(
        dir.path(),
        "project/.bbhome/devin-share/cli/sessions.db",
        "",
        Format::DevinDb,
    );
    source(dir.path(), ".claude/projects/p/s.jsonl", "", Format::Claude);
    source(
        dir.path(),
        "node_modules/example/.claude/projects/p/fake.jsonl",
        "",
        Format::Claude,
    );
    source(
        dir.path(),
        ".codex/archived_sessions/rollout-old.jsonl",
        "",
        Format::Codex,
    );
    let found = discover::discover(&[dir.path().into()], &[a]);
    assert!(found.warnings.is_empty());
    assert_eq!(found.sources.len(), 3);
    assert!(found.sources.iter().any(|s| s.format == Format::DevinDb));
}

#[test]
fn explicit_custom_directory_can_be_indexed_without_a_standard_profile_name() {
    let dir = TempDir::new().unwrap();
    source(dir.path(), "custom/p/s.jsonl", "", Format::Claude);
    let found = discover::discover(
        &[],
        &[Source {
            format: Format::Claude,
            path: dir.path().join("custom"),
        }],
    );
    assert_eq!(found.sources.len(), 1);
}

#[test]
fn atif_extracts_tool_results_and_rejects_unknown_major_versions() {
    let dir = TempDir::new().unwrap();
    let mut v = json!({"schema_version":"ATIF-v1.7","session_id":"d","agent":{"name":"devin","model_name":"m"},"steps":[{"step_id":1,"source":"user","message":"question"},{"step_id":2,"source":"agent","message":"answer","tool_calls":[{"function_name":"read","arguments":{"path":"x"}}],"observation":{"results":[{"source_call_id":"call","content":"result"}]}}]});
    let s = source(dir.path(), "d.json", &v.to_string(), Format::Atif);
    let p = parse::parse(&s).unwrap();
    assert_eq!(p.sessions[0].messages.len(), 4);
    assert!(!p.sessions[0].native_resume);
    v["schema_version"] = json!("ATIF-v2.0");
    fs::write(&s.path, v.to_string()).unwrap();
    assert!(parse::parse(&s).is_err());
}

#[test]
fn archive_import_reads_members_without_extracting_them() {
    let dir = TempDir::new().unwrap();
    let member = ".claude/projects/p/archived.jsonl";
    source(
        dir.path(),
        member,
        &lines(&[
            json!({"type":"user","sessionId":"archive-id","message":{"content":"archived needle"}}),
        ]),
        Format::Claude,
    );
    let path = dir.path().join("backup.tar");
    let status = Command::new("tar")
        .arg("-cf")
        .arg(&path)
        .arg("-C")
        .arg(dir.path())
        .arg(member)
        .status()
        .unwrap();
    assert!(status.success());
    fs::remove_dir_all(dir.path().join(".claude")).unwrap();
    let p = parse::parse(&Source {
        format: Format::Archive,
        path,
    })
    .unwrap();
    assert_eq!(p.sessions.len(), 1);
    assert_eq!(p.sessions[0].key, "claude:archive-id");
    assert!(!p.sessions[0].native_resume);
    assert!(!dir.path().join(".claude").exists());
}

fn native_setup(dir: &Path) -> (Store, PathBuf, String) {
    let mut db = store(dir);
    let mut raw = codex("native-id", "User request with 🦀");
    raw = raw.replace("/work", &dir.to_string_lossy());
    let s = source(
        dir,
        "profile/sessions/2026/rollout-native.jsonl",
        &raw,
        Format::Codex,
    );
    index::index(&mut db, &[s], false, false);
    (db, dir.join("index.sqlite"), "codex:native-id".into())
}

#[test]
fn native_resume_selects_original_profile_and_uses_argv_without_a_shell() {
    let dir = TempDir::new().unwrap();
    let (db, path, key) = native_setup(dir.path());
    let p = resume::plan(
        &db,
        &path,
        &key,
        ResumeOptions {
            agent: None,
            cwd: None,
            model: None,
            prompt: Some("$(touch unexpected); literal"),
            force_handoff: false,
            max_bytes: 4096,
        },
    )
    .unwrap();
    assert_eq!(p.mode, "native");
    assert_eq!(p.command.program, "codex");
    assert_eq!(
        p.command.args,
        vec!["resume", "native-id", "--", "$(touch unexpected); literal"]
    );
    assert_eq!(
        p.command.env["CODEX_HOME"],
        dir.path().join("profile").to_string_lossy()
    );
    assert!(p.context_file.is_none());
}

#[test]
fn cross_agent_resume_creates_private_context_and_new_session_command() {
    let dir = TempDir::new().unwrap();
    let (db, path, key) = native_setup(dir.path());
    let p = resume::plan(
        &db,
        &path,
        &key,
        ResumeOptions {
            agent: Some("claude"),
            cwd: None,
            model: None,
            prompt: None,
            force_handoff: false,
            max_bytes: 4096,
        },
    )
    .unwrap();
    assert_eq!(p.mode, "handoff");
    assert_eq!(p.command.program, "claude");
    assert!(!p.command.args.iter().any(|a| a == "--resume"));
    assert!(p.command.env.is_empty());
    let packet = p.context_file.unwrap();
    let body = fs::read_to_string(&packet).unwrap();
    assert!(body.contains("User request with 🦀"));
    assert!(body.contains("historical data"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(packet).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

#[test]
fn handoff_budget_is_utf8_safe_and_marks_omitted_entries() {
    let dir = TempDir::new().unwrap();
    let (mut db, path, key) = native_setup(dir.path());
    let mut s = Session::new("codex", "native-id", "test", 1000);
    s.cwd = Some(dir.path().to_string_lossy().into_owned());
    s.messages.push(parse::message(
        1,
        "user",
        "text",
        "🦀".repeat(10000),
        None,
        "line:1".into(),
    ));
    db.replace(
        &Source {
            format: Format::Codex,
            path: dir.path().join("large"),
        },
        "",
        "",
        &Parsed {
            sessions: vec![s],
            ..Default::default()
        },
    )
    .unwrap();
    let t = db.read(&key, &Filter::default(), 100, 0, None).unwrap();
    let (packet, truncated) = resume::handoff_packet(&t, &path, 4096).unwrap();
    assert!(truncated);
    assert!(packet.len() <= 4096);
    assert!(packet.contains("omitted"));
    assert!(packet.contains("ag --db"));
}

#[test]
fn ambiguous_native_id_requires_agent_prefix() {
    let dir = TempDir::new().unwrap();
    let mut db = store(dir.path());
    let a = Session::new("claude", "shared", "a", 100);
    let b = Session::new("codex", "shared", "b", 100);
    db.replace(
        &Source {
            format: Format::Tcode,
            path: dir.path().join("source"),
        },
        "",
        "",
        &Parsed {
            sessions: vec![a, b],
            ..Default::default()
        },
    )
    .unwrap();
    assert!(db.resolve("shared").is_err());
    assert_eq!(db.resolve("claude:shared").unwrap().agent, "claude");
}

#[test]
fn paginated_chunks_reassemble_long_unicode_entries_exactly() {
    let dir = TempDir::new().unwrap();
    let mut db = store(dir.path());
    let original = format!("opening {} tail", "🦀é\n".repeat(3000));
    let s = source(
        dir.path(),
        "rollout.jsonl",
        &codex("long", &original),
        Format::Codex,
    );
    assert_eq!(index::index(&mut db, &[s], false, false).failed, 0);
    let mut restored = String::new();
    let mut offset = 0;
    loop {
        let t = db
            .read("codex:long", &Filter::default(), 2, offset, None)
            .unwrap();
        assert_eq!(t.total_messages, 1);
        assert!(t.total_entries > 1);
        for m in &t.messages {
            assert_eq!(m.text_offset, restored.chars().count());
            assert!(m.text.chars().count() <= agent_sessions::store::READ_CHUNK_CHARS);
            restored.push_str(&m.text);
        }
        if !t.has_more {
            break;
        }
        offset += 2;
    }
    assert_eq!(restored, original);
    assert_eq!(
        db.search_sessions("(?s)opening.*tail", true, false, &Filter::default())
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn codex_repeated_item_id_keeps_the_final_completed_content() {
    let raw = codex("update", "partial")
        + &lines(&[
            json!({"type":"response_item","payload":{"type":"message","id":"m1","role":"user","content":[{"type":"input_text","text":"completed"}]}}),
        ]);
    let p = parse::parse_lines(Format::Codex, Cursor::new(raw), "rollout.jsonl").unwrap();
    assert_eq!(p.sessions[0].messages.len(), 1);
    assert_eq!(p.sessions[0].messages[0].text, "completed");
}

#[test]
fn incomplete_sources_are_retried_without_a_timestamp_change() {
    let dir = TempDir::new().unwrap();
    let mut db = store(dir.path());
    let s = source(
        dir.path(),
        "rollout.jsonl",
        &(codex("partial", "valid") + "{\"type\":"),
        Format::Codex,
    );
    assert_eq!(
        index::index(&mut db, std::slice::from_ref(&s), false, false).indexed,
        1
    );
    assert_eq!(index::index(&mut db, &[s], false, false).indexed, 1);
}

#[test]
fn verify_detects_same_size_same_mtime_content_changes() {
    let dir = TempDir::new().unwrap();
    let mut db = store(dir.path());
    let s = source(
        dir.path(),
        "rollout.jsonl",
        &codex("same", "before"),
        Format::Codex,
    );
    let mtime = fs::metadata(&s.path).unwrap().modified().unwrap();
    assert_eq!(
        index::index(&mut db, std::slice::from_ref(&s), false, false).indexed,
        1
    );
    fs::write(&s.path, codex("same", "afterx")).unwrap();
    fs::File::options()
        .write(true)
        .open(&s.path)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(mtime))
        .unwrap();
    assert_eq!(
        index::index(&mut db, std::slice::from_ref(&s), false, false).unchanged,
        1
    );
    assert_eq!(index::index(&mut db, &[s], true, false).indexed, 1);
    assert_eq!(
        db.search_sessions("afterx", false, false, &Filter::default())
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn regex_snippets_are_bounded_even_for_a_whole_large_entry_match() {
    let dir = TempDir::new().unwrap();
    let mut db = store(dir.path());
    let s = source(
        dir.path(),
        "rollout.jsonl",
        &codex("large", &"🦀".repeat(10000)),
        Format::Codex,
    );
    index::index(&mut db, &[s], false, false);
    let hits = db
        .search_sessions("(?s).*", true, false, &Filter::default())
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert!(hits[0].snippet.len() < 500);
}

#[cfg(unix)]
#[test]
fn launching_uses_literal_argv_and_propagates_the_child_exit_code() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new().unwrap();
    let (db, path, key) = native_setup(dir.path());
    let mut p = resume::plan(
        &db,
        &path,
        &key,
        ResumeOptions {
            agent: None,
            cwd: None,
            model: None,
            prompt: Some("$(touch injected); literal"),
            force_handoff: false,
            max_bytes: 4096,
        },
    )
    .unwrap();
    let stub = dir.path().join("stub-agent");
    let capture = dir.path().join("args");
    fs::write(
        &stub,
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$CAPTURE\"\nexit 7\n",
    )
    .unwrap();
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o700)).unwrap();
    p.command.program = stub.to_string_lossy().into_owned();
    p.command
        .env
        .insert("CAPTURE".into(), capture.to_string_lossy().into_owned());
    assert_eq!(resume::execute(&p).unwrap(), 7);
    assert!(
        fs::read_to_string(capture)
            .unwrap()
            .contains("$(touch injected); literal")
    );
    assert!(!dir.path().join("injected").exists());
}

#[test]
fn checkout_binary_finds_the_launchers_index_and_installed_binary_does_not() {
    let dir = TempDir::new().unwrap();
    fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname='agent-sessions'\n",
    )
    .unwrap();
    fs::create_dir_all(dir.path().join(".local")).unwrap();
    let index = dir.path().join(".local/index.sqlite");
    fs::write(&index, []).unwrap();
    for profile in ["debug", "release"] {
        assert_eq!(
            index::checkout_index(&dir.path().join(format!("target/{profile}/ag"))),
            Some(index.clone())
        );
    }
    assert_eq!(index::checkout_index(&dir.path().join("bin/ag")), None);
    fs::remove_file(index).unwrap();
    assert_eq!(
        index::checkout_index(&dir.path().join("target/release/ag")),
        None
    );
}

#[test]
fn generated_titles_skip_injected_environment_messages() {
    let raw = codex(
        "title",
        "<environment_context>\nMachine settings\n</environment_context>",
    ) + &lines(&[
        json!({"type":"response_item","payload":{"type":"message","id":"real","role":"user","content":[{"type":"input_text","text":"Fix clipboard synchronization"}]}}),
    ]);
    let parsed = parse::parse_lines(Format::Codex, Cursor::new(raw), "rollout.jsonl").unwrap();
    assert_eq!(parsed.sessions[0].title, "Fix clipboard synchronization");
}

#[test]
fn version_one_indexes_migrate_off_fts_triggers_and_stay_searchable() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("index.sqlite");
    let first = source(
        dir.path(),
        "rollout-a.jsonl",
        &codex("a", "oldword"),
        Format::Codex,
    );
    index::index(
        &mut store(dir.path()),
        std::slice::from_ref(&first),
        false,
        false,
    );
    // Recreate the version 1 layout, whose triggers kept FTS in sync row by row.
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER messages_ai AFTER INSERT ON messages BEGIN INSERT INTO messages_fts(rowid,text) VALUES(new.id,new.text); END;
         CREATE TRIGGER messages_ad AFTER DELETE ON messages BEGIN INSERT INTO messages_fts(messages_fts,rowid,text) VALUES('delete',old.id,old.text); END;
         PRAGMA user_version=1;",
    )
    .unwrap();
    drop(conn);
    let mut db = store(dir.path());
    let version: i64 = db
        .conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    let triggers: i64 = db
        .conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='trigger'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!((version, triggers), (2, 0));
    let changed = source(
        dir.path(),
        "rollout-a.jsonl",
        &codex("a", "newword"),
        Format::Codex,
    );
    index::index(&mut db, &[changed], false, true);
    let hits = |q: &str| {
        db.search_sessions(q, false, false, &Filter::default())
            .unwrap()
            .len()
    };
    assert_eq!((hits("oldword"), hits("newword")), (0, 1));
    db.check().unwrap();
}
