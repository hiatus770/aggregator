#[cfg(unix)]
mod unix {
    use std::{fs, path::Path, process::Command};
    use tempfile::TempDir;

    fn install(root: &Path) -> Command {
        let mut command = Command::new("sh");
        command
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/install.sh"))
            .arg("--binary")
            .arg(env!("CARGO_BIN_EXE_ag"))
            .arg("--bin-dir")
            .arg(root.join("local bin"))
            .arg("--instructions-home")
            .arg(root.join("profile"));
        command
    }

    #[test]
    fn install_preserves_rules_and_is_idempotent_with_optional_agent_profiles() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let profile = root.join("profile");
        for p in [".config/devin", ".config/opencode", ".pi/agent", ".copilot"] {
            fs::create_dir_all(profile.join(p)).unwrap();
        }
        let devin = profile.join(".config/devin/AGENTS.md");
        let opencode = profile.join(".config/opencode/AGENTS.md");
        fs::write(&devin, "Existing rule without a final newline").unwrap();
        fs::write(&opencode, "OpenCode rule\n").unwrap();
        for _ in 0..2 {
            let output = install(root).output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let binary = root.join("local bin/ag");
        assert!(
            fs::symlink_metadata(&binary)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(
            Command::new(&binary)
                .arg("--version")
                .status()
                .unwrap()
                .success()
        );
        for p in [
            ".codex/AGENTS.md",
            ".claude/CLAUDE.md",
            ".config/devin/AGENTS.md",
            ".config/opencode/AGENTS.md",
            ".pi/agent/AGENTS.md",
            ".copilot/copilot-instructions.md",
        ] {
            let text = fs::read_to_string(profile.join(p)).unwrap();
            assert_eq!(text.matches("The `ag` CLI indexes").count(), 1);
            assert_eq!(text.matches("Run `ag --help`").count(), 1);
        }
        assert!(
            fs::read_to_string(devin)
                .unwrap()
                .starts_with("Existing rule without a final newline\n")
        );
        assert!(
            fs::read_to_string(opencode)
                .unwrap()
                .starts_with("OpenCode rule\n")
        );
    }

    #[test]
    fn install_respects_overrides_and_does_not_mask_opencode_fallback() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let profile = root.join("profile");
        fs::create_dir_all(profile.join(".codex")).unwrap();
        fs::create_dir_all(profile.join(".config/opencode")).unwrap();
        fs::write(profile.join(".codex/AGENTS.override.md"), "Override rule\n").unwrap();
        fs::write(profile.join(".codex/AGENTS.md"), "Base rule\n").unwrap();
        let out = install(root)
            .env_remove("OPENCODE_DISABLE_CLAUDE_CODE")
            .env_remove("OPENCODE_DISABLE_CLAUDE_CODE_PROMPT")
            .output()
            .unwrap();
        assert!(out.status.success());
        assert!(
            fs::read_to_string(profile.join(".codex/AGENTS.override.md"))
                .unwrap()
                .contains("ag --help")
        );
        assert_eq!(
            fs::read_to_string(profile.join(".codex/AGENTS.md")).unwrap(),
            "Base rule\n"
        );
        assert!(!profile.join(".config/opencode/AGENTS.md").exists());
        assert!(
            fs::read_to_string(profile.join(".claude/CLAUDE.md"))
                .unwrap()
                .contains("ag --help")
        );
    }

    #[test]
    fn binary_only_install_does_not_create_instruction_files() {
        let temp = TempDir::new().unwrap();
        let out = install(temp.path())
            .arg("--no-instructions")
            .output()
            .unwrap();
        assert!(out.status.success());
        assert!(temp.path().join("local bin/ag").exists());
        assert!(!temp.path().join("profile").exists());
    }
}
