use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{Value, json};

const EXE: &str = env!("CARGO_BIN_EXE_agentdash");
const TEMPLATE: &str = include_str!("../kits/codex/hooks.json");

struct Project(PathBuf);

impl Project {
    fn new(name: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("agentdash-codex-kit-{name}-{}", std::process::id()));
        fs::create_dir(&dir).expect("create test project");
        Self(dir)
    }

    fn hooks(&self) -> PathBuf {
        self.0.join(".codex/hooks.json")
    }

    fn seed(&self, bytes: impl AsRef<[u8]>) {
        let path = self.hooks();
        fs::create_dir_all(path.parent().expect("hook directory")).expect("create .codex");
        fs::write(path, bytes).expect("seed hooks.json");
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn install(mode: &str, hooks: &Path) -> Output {
    Command::new(EXE)
        .args(["install-codex-hooks", mode])
        .arg(hooks)
        .output()
        .expect("run hook installer")
}

fn success(output: &Output) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn merges_mixed_groups_without_losing_foreign_commands_or_metadata() {
    let project = Project::new("mixed");
    let path = project.hooks();
    let template: Value = serde_json::from_str(TEMPLATE).expect("read template");
    let default_group = &template["hooks"]["PostToolUse"][0];
    let current = &default_group["hooks"][0];
    let earlier = json!({"type": "command", "command": "agentdash hook --host codex posttooluse"});
    let first = json!({"type": "command", "command": "audit-user-tool", "timeout": 3});
    let last = json!({"type": "command", "command": "echo 'agentdash hook --host codex posttooluse || true'"});
    let scoped =
        json!({"matcher": "^Bash$", "hooks": [{"type": "command", "command": "audit-shell"}]});
    let startup = json!([{"matcher": "startup", "hooks": [{"type": "command", "command": "load-user-context"}]}]);
    let custom_stop = json!([{"hooks": [{"type": "command", "command": "agentdash hook --host codex stop || true", "timeout": 17}]}]);
    let before = json!({
        "$schema": "https://example.test/hooks.schema.json",
        "hookMetadata": {"source": "user"},
        "hooks": {
            "PostToolUse": [
                {"matcher": "*", "description": "mixed", "hooks": [first, earlier, last]},
                scoped,
                default_group,
            ],
            "SessionStart": startup,
            "Stop": custom_stop,
        }
    });
    project.seed(before.to_string());

    success(&install("add", &path));
    let once = fs::read(&path).expect("read merged file");
    let after: Value = serde_json::from_slice(&once).expect("parse merged file");
    assert_eq!(after["$schema"], before["$schema"]);
    assert_eq!(after["hookMetadata"], before["hookMetadata"]);
    assert_eq!(after["hooks"]["SessionStart"], startup);
    assert_eq!(after["hooks"]["Stop"], custom_stop);
    assert_eq!(
        after["hooks"]["PostToolUse"],
        json!([{"matcher": "*", "description": "mixed", "hooks": [first, current, last]}, scoped]),
    );
    for event in ["SubagentStart", "SubagentStop"] {
        assert_eq!(after["hooks"][event], template["hooks"][event]);
    }
    success(&install("add", &path));
    assert_eq!(fs::read(&path).expect("read second install"), once);

    success(&install("remove", &path));
    let removed = fs::read(&path).expect("read after switching to plugin");
    let after: Value = serde_json::from_slice(&removed).expect("parse after switching to plugin");
    assert_eq!(
        after["hooks"]["PostToolUse"],
        json!([{"matcher": "*", "description": "mixed", "hooks": [first, last]}, scoped]),
    );
    assert_eq!(after["hooks"]["SessionStart"], startup);
    assert_eq!(after["hooks"]["Stop"], custom_stop);
    assert_eq!(after["hooks"]["SubagentStart"], json!([]));
    assert_eq!(after["hooks"]["SubagentStop"], json!([]));
    success(&install("remove", &path));
    assert_eq!(fs::read(&path).expect("read second removal"), removed);
}

#[test]
fn invalid_or_unexpected_json_remains_byte_for_byte() {
    let project = Project::new("invalid");
    let path = project.hooks();
    for original in [
        "{broken",
        "[]",
        r#"{"hooks":false}"#,
        r#"{"hooks":{"PostToolUse":false}}"#,
        r#"{"hooks":{"PostToolUse":[{"matcher":"Bash"}]}}"#,
        r#"{"hooks":{"PostToolUse":[]},"hooks":{"SessionStart":[]}}"#,
        r#"{"hooks":{"PostToolUse":[],"PostToolUse":[{"hooks":[]}]}}"#,
        r#"{"hooks":{"PostToolUse":[{"hooks":[{"type":"command","command":"echo one","command":"echo two"}]}]}}"#,
    ] {
        project.seed(original);
        for mode in ["add", "remove"] {
            assert!(!install(mode, &path).status.success());
            assert_eq!(fs::read_to_string(&path).expect("read original"), original);
        }
    }
}

#[test]
fn global_plugin_mode_leaves_a_fresh_project_hook_directory_absent() {
    let project = Project::new("global");
    success(&install("remove", &project.hooks()));
    assert!(!project.0.join(".codex").exists());
}

#[cfg(unix)]
#[test]
fn read_only_config_and_linked_hook_path_are_preserved() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let project = Project::new("read-only");
    let path = project.hooks();
    let original = r#"{"hooks":{}}"#;
    project.seed(original);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o400)).expect("lock existing config");
    assert!(!install("add", &path).status.success());
    assert_eq!(fs::read_to_string(&path).expect("read original"), original);

    let linked = Project::new("linked");
    let link = linked.hooks();
    fs::create_dir(link.parent().expect("linked hook directory")).expect("create linked .codex");
    symlink(&path, &link).expect("link to original");
    assert!(!install("add", &link).status.success());
    assert!(fs::symlink_metadata(&link).expect("read link").is_symlink());
    assert_eq!(
        fs::read_to_string(path).expect("read untouched target"),
        original
    );
}
