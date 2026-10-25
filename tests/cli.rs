use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
};
use tempfile::TempDir;

fn ag(dir: &Path, args: &[&str]) -> Value {
    let out = Command::new(env!("CARGO_BIN_EXE_ag"))
        .arg("--db")
        .arg(dir.join("index.sqlite"))
        .arg("--json")
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn search_and_read_are_session_paginated_and_next_commands_keep_options() {
    let dir = TempDir::new().unwrap();
    let sources = dir.path().join(".codex/sessions");
    fs::create_dir_all(&sources).unwrap();
    for n in 0..3 {
        let mut records = vec![
            json!({"type":"session_meta","payload":{"id":format!("session-{n}"),"source":"cli"}}),
        ];
        for i in 0..3 {
            records.push(json!({"type":"response_item","payload":{"type":"message","id":format!("m-{i}"),"role":"user","content":[{"type":"input_text","text":format!("clipboard wayland match {i}")}]}}));
        }
        fs::write(
            sources.join(format!("rollout-{n}.jsonl")),
            records.iter().map(|v| format!("{v}\n")).collect::<String>(),
        )
        .unwrap();
    }
    let report = ag(dir.path(), &["index", "--root", sources.to_str().unwrap()]);
    assert_eq!(report["report"]["failed"], 0);
    let first = ag(
        dir.path(),
        &[
            "search",
            "clipboard|wayland",
            "--regex",
            "--agent",
            "codex",
            "--page-size",
            "2",
        ],
    );
    assert_eq!(first["total_sessions"], 3);
    assert_eq!(first["sessions"].as_array().unwrap().len(), 2);
    assert_eq!(first["sessions"][0]["matches"], 3);
    assert!(first["has_more"].as_bool().unwrap());
    let next = first["next_command"].as_str().unwrap();
    assert!(next.contains("--page 2"));
    assert!(next.contains("--regex"));
    assert!(next.contains("--agent codex"));
    assert!(next.contains("--json"));
    let second = ag(
        dir.path(),
        &[
            "search",
            "clipboard|wayland",
            "--regex",
            "--page-size",
            "2",
            "--page",
            "2",
        ],
    );
    assert_eq!(second["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(second["has_more"], false);
    let key = first["sessions"][0]["session"]["key"].as_str().unwrap();
    let read = ag(dir.path(), &["read", key, "--page-size", "2"]);
    assert_eq!(read["transcript"]["total_messages"], 3);
    assert_eq!(read["transcript"]["messages"].as_array().unwrap().len(), 2);
    let last = ag(
        dir.path(),
        &["read", key, "--page-size", "2", "--page", "2"],
    );
    assert_eq!(last["transcript"]["messages"].as_array().unwrap().len(), 1);
    assert_eq!(last["transcript"]["has_more"], false);
    let beyond = ag(dir.path(), &["read", key, "--page", "100"]);
    assert!(
        beyond["transcript"]["messages"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(ag(dir.path(), &["check"])["ok"], true);
}

#[test]
fn invalid_regex_and_invalid_page_exit_nonzero_without_launching_any_agent() {
    let dir = TempDir::new().unwrap();
    for args in [["search", "[", "--regex"], ["read", "missing", "--page=0"]] {
        let out = Command::new(env!("CARGO_BIN_EXE_ag"))
            .arg("--db")
            .arg(dir.path().join("index.sqlite"))
            .arg("--json")
            .args(args)
            .output()
            .unwrap();
        assert!(!out.status.success());
    }
}

#[test]
fn searching_missing_or_empty_index_explains_the_problem_instead_of_zero_results() {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("empty.sqlite");
    let search = || {
        Command::new(env!("CARGO_BIN_EXE_ag"))
            .arg("--db")
            .arg(&db)
            .args(["search", "wayland", "--regex"])
            .output()
            .unwrap()
    };
    let missing = search();
    assert!(!missing.status.success());
    assert!(!db.exists());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("ag index"));
    drop(agent_sessions::store::Store::open(&db).unwrap());
    let empty = search();
    assert!(!empty.status.success());
    let error = String::from_utf8_lossy(&empty.stderr);
    assert!(error.contains("empty"));
    assert!(error.contains("ag index"));
    assert!(empty.stdout.is_empty());
}

fn resume_fixture(root: &Path) {
    let input = root.join(".codex/sessions");
    fs::create_dir_all(&input).unwrap();
    let records = [
        json!({"type":"session_meta","payload":{"id":"browse-me","source":"cli","cwd":root.to_string_lossy()}}),
        json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Fixture request for the interactive resume flow"}]}}),
    ];
    fs::write(
        input.join("rollout-browse-me.jsonl"),
        records.iter().map(|v| format!("{v}\n")).collect::<String>(),
    )
    .unwrap();
    ag(root, &["index", "--root", input.to_str().unwrap()]);
}

#[test]
fn resume_without_id_browses_then_selects_a_provider_and_dry_runs() {
    let temp = TempDir::new().unwrap();
    resume_fixture(temp.path());
    let mut child = Command::new(env!("CARGO_BIN_EXE_ag"))
        .arg("--db")
        .arg(temp.path().join("index.sqlite"))
        .args(["resume", "--dry-run"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"1\n1\n").unwrap();
    let result = child.wait_with_output().unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let menu = String::from_utf8_lossy(&result.stderr);
    let output = String::from_utf8_lossy(&result.stdout);
    assert!(menu.contains("Recent sessions"));
    assert!(menu.contains("Choose an agent"));
    assert!(output.contains("handoff:"));
    assert!(output.contains("claude --"));
    assert!(!output.contains("claude --resume"));
}

#[test]
fn json_resume_requires_id_and_noninteractive_explicit_id_keeps_original_agent() {
    let temp = TempDir::new().unwrap();
    resume_fixture(temp.path());
    let output = Command::new(env!("CARGO_BIN_EXE_ag"))
        .arg("--db")
        .arg(temp.path().join("index.sqlite"))
        .args(["resume", "--dry-run", "--json"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("requires a session key"));
    let plan = ag(temp.path(), &["resume", "codex:browse-me", "--dry-run"]);
    assert_eq!(plan["plan"]["mode"], "native");
    assert_eq!(plan["plan"]["command"]["program"], "codex");
}

#[cfg(unix)]
#[test]
fn browser_launches_the_chosen_provider_with_context_end_to_end() {
    use std::os::unix::fs::PermissionsExt;
    let temp = TempDir::new().unwrap();
    resume_fixture(temp.path());
    let bin = temp.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let stub = bin.join("claude");
    fs::write(&stub, "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$CAPTURE\"\n").unwrap();
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o700)).unwrap();
    let capture = temp.path().join("captured-args");
    let mut child = Command::new(env!("CARGO_BIN_EXE_ag"))
        .arg("--db")
        .arg(temp.path().join("index.sqlite"))
        .arg("resume")
        .env(
            "PATH",
            format!(
                "{}:{}",
                bin.display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        .env("CAPTURE", &capture)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"1\n1\n").unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let args = fs::read_to_string(capture).unwrap();
    assert!(args.contains("Read the previous conversation context from"));
    assert!(!args.contains("--resume"));
    let packets = fs::read_dir(temp.path().join("handoffs"))
        .unwrap()
        .map(|p| p.unwrap().path())
        .collect::<Vec<_>>();
    assert_eq!(packets.len(), 1);
    assert!(
        fs::read_to_string(&packets[0])
            .unwrap()
            .contains("Fixture request for the interactive resume flow")
    );
}

#[test]
fn local_search_matches_current_directory_only_and_preserves_pagination() {
    let dir = TempDir::new().unwrap();
    let sources = dir.path().join(".codex/sessions");
    let project = dir.path().join("project");
    fs::create_dir_all(&sources).unwrap();
    fs::create_dir_all(project.join("child")).unwrap();
    let project = project.canonicalize().unwrap();
    let paths = [
        Some(project.clone()),
        Some(project.clone()),
        Some(project.join("child")),
        Some(project.with_file_name("project-other")),
        None,
    ];
    for (n, cwd) in paths.iter().enumerate() {
        let metadata = json!({"type":"session_meta","payload":{"id":format!("local-{n}"),"source":"cli","cwd":cwd}});
        let message = json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"wayland"}]}});
        fs::write(
            sources.join(format!("rollout-local-{n}.jsonl")),
            format!("{metadata}\n{message}\n"),
        )
        .unwrap();
    }
    assert_eq!(
        ag(dir.path(), &["index", "--root", sources.to_str().unwrap()])["report"]["failed"],
        0
    );
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_ag"))
            .current_dir(&project)
            .arg("--db")
            .arg(dir.path().join("index.sqlite"))
            .arg("--json")
            .args(args)
            .output()
            .unwrap()
    };
    for mode in [vec![], vec!["--regex"], vec!["--fts"]] {
        let mut args = vec!["search", "wayland"];
        args.extend(mode);
        let global = run(&args);
        assert!(global.status.success());
        let global: Value = serde_json::from_slice(&global.stdout).unwrap();
        assert_eq!(global["total_sessions"], 5);
        args.extend(["--local", "--agent", "codex", "--page-size", "1"]);
        let first = run(&args);
        assert!(
            first.status.success(),
            "{}",
            String::from_utf8_lossy(&first.stderr)
        );
        let first: Value = serde_json::from_slice(&first.stdout).unwrap();
        assert_eq!(first["total_sessions"], 2);
        assert_eq!(
            first["sessions"][0]["session"]["cwd"],
            project.to_str().unwrap()
        );
        assert_eq!(first["sessions"].as_array().unwrap().len(), 1);
        assert!(first["next_command"].as_str().unwrap().contains("--local"));
        args.extend(["--page", "2"]);
        let second = run(&args);
        assert!(second.status.success());
        let second: Value = serde_json::from_slice(&second.stdout).unwrap();
        assert_eq!(second["total_sessions"], 2);
        assert_eq!(second["has_more"], false);
        assert_ne!(
            first["sessions"][0]["session"]["key"],
            second["sessions"][0]["session"]["key"]
        );
        assert_eq!(
            second["sessions"][0]["session"]["cwd"],
            project.to_str().unwrap()
        );
    }
    let descendants = run(&["search", "wayland", "--cwd", project.to_str().unwrap()]);
    assert!(descendants.status.success());
    let descendants: Value = serde_json::from_slice(&descendants.stdout).unwrap();
    assert_eq!(descendants["total_sessions"], 3);
    let conflict = run(&["search", "wayland", "--local", "--cwd", "/"]);
    assert!(!conflict.status.success());
    assert!(String::from_utf8_lossy(&conflict.stderr).contains("cannot be used with"));
    let local_resume = run(&["resume", "codex:local-0", "--local", "--dry-run"]);
    assert!(
        local_resume.status.success(),
        "{}",
        String::from_utf8_lossy(&local_resume.stderr)
    );
    let foreign_resume = run(&["resume", "codex:local-2", "--local", "--dry-run"]);
    assert!(!foreign_resume.status.success());
    assert!(
        String::from_utf8_lossy(&foreign_resume.stderr)
            .contains("not recorded in the current directory")
    );
    let mut browser = Command::new(env!("CARGO_BIN_EXE_ag"))
        .current_dir(&project)
        .arg("--db")
        .arg(dir.path().join("index.sqlite"))
        .args(["resume", "--local", "--dry-run"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    browser
        .stdin
        .take()
        .unwrap()
        .write_all(b"1\ncodex\n")
        .unwrap();
    let browser = browser.wait_with_output().unwrap();
    assert!(
        browser.status.success(),
        "{}",
        String::from_utf8_lossy(&browser.stderr)
    );
    assert!(String::from_utf8_lossy(&browser.stderr).contains("2 matching sessions"));
    let local_list = run(&["list", "--local"]);
    assert!(
        local_list.status.success(),
        "{}",
        String::from_utf8_lossy(&local_list.stderr)
    );
    let local_list: Value = serde_json::from_slice(&local_list.stdout).unwrap();
    assert_eq!(local_list["sessions"].as_array().unwrap().len(), 2);
}
