use std::{
    fs,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    process::{Command, Output},
};

struct Fixture {
    _root: tempfile::TempDir,
    home: PathBuf,
    suite: PathBuf,
    profile: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().canonicalize().unwrap();
        let home = base.join("home");
        fs::create_dir(&home).unwrap();
        Self {
            _root: root,
            home,
            suite: base.join("suite's home"),
            profile: base.join("claude profile"),
        }
    }

    fn sync(&self, profile: Option<&Path>, flags: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_asuite"));
        command
            .env_clear()
            .env("HOME", &self.home)
            .env("AGENTHUB_HOME", self.home.join(".agent-hub"))
            .env("AGENT_SUITE_HOME", &self.suite)
            .args(["sync", "--hosts", "hooks", "--json"])
            .args(flags);
        if let Some(profile) = profile {
            command.env("CLAUDE_CONFIG_DIR", profile);
        }
        command.output().unwrap()
    }
}

fn change(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    value[0]["change"].as_str().unwrap().to_owned()
}

#[test]
fn hooks_preview_apply_and_undo_keep_foreign_settings_byte_for_byte() {
    let fixture = Fixture::new();
    fs::create_dir(&fixture.profile).unwrap();
    let file = fixture.profile.join("settings.json");
    let foreign =
        r#"{"matcher": "Bash", "hooks": [ {"type":"command","command":"echo personal"} ]}"#;
    let before = format!(
        "{{\n  \"statusLine\" : {{ \"type\": \"command\", \"command\" : \"echo status\" }},\n  \"hooks\": {{\n    \"PostToolUse\" : [ {foreign} ],\n    \"Stop\": []\n  }}\n}}\n"
    );
    fs::write(&file, &before).unwrap();

    assert_eq!(change(fixture.sync(Some(&fixture.profile), &[])), "replace");
    assert_eq!(fs::read_to_string(&file).unwrap(), before);
    assert!(!fixture.suite.exists());

    assert_eq!(
        change(fixture.sync(Some(&fixture.profile), &["--apply"])),
        "replace"
    );
    let configured = fs::read_to_string(&file).unwrap();
    assert!(configured.contains(foreign));
    assert!(
        configured.contains(r#""statusLine" : { "type": "command", "command" : "echo status" }"#)
    );
    let json: serde_json::Value = serde_json::from_str(&configured).unwrap();
    let post = &json["hooks"]["PostToolUse"][1];
    assert_eq!(post["matcher"], "Bash");
    let post_command = post["hooks"][0]["command"].as_str().unwrap();
    assert!(post_command.ends_with(" govern hook post-tool-use"));
    assert!(post_command.contains("bin/asuite'"));
    assert!(post_command.contains("AGENT_SUITE_HOME="));
    let prompt = &json["hooks"]["UserPromptSubmit"][0]["hooks"][0]["command"];
    assert!(
        prompt
            .as_str()
            .unwrap()
            .ends_with(" govern hook user-prompt-submit")
    );
    assert!(fixture.suite.join("bin/asuite").is_file());
    assert!(!fixture.home.join(".claude").exists());

    assert_eq!(
        change(fixture.sync(Some(&fixture.profile), &["--apply"])),
        "unchanged"
    );
    assert_eq!(fs::read_to_string(&file).unwrap(), configured);
    assert_eq!(
        change(fixture.sync(Some(&fixture.profile), &["--undo"])),
        "restored"
    );
    assert_eq!(fs::read_to_string(&file).unwrap(), before);
}

#[test]
fn hooks_undo_removes_new_settings_and_apply_refuses_symlinks() {
    let fixture = Fixture::new();
    let file = fixture.home.join(".claude/settings.json");
    assert_eq!(change(fixture.sync(None, &["--apply"])), "add");
    assert!(file.is_file());
    assert_eq!(change(fixture.sync(None, &["--undo"])), "removed");
    assert!(!file.exists());

    let foreign = fixture.home.join("foreign.json");
    fs::write(&foreign, "{}\n").unwrap();
    symlink(&foreign, &file).unwrap();
    let result = fixture.sync(None, &["--apply"]);
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stdout).contains("unsafe-path"));
    assert!(file.is_symlink());
    assert_eq!(fs::read_to_string(foreign).unwrap(), "{}\n");
}

#[test]
fn undo_after_a_foreign_edit_removes_only_the_managed_groups() {
    let fixture = Fixture::new();
    fs::create_dir(&fixture.profile).unwrap();
    let file = fixture.profile.join("settings.json");
    fs::write(&file, "{\n  \"model\": \"opus\"\n}\n").unwrap();
    assert_eq!(
        change(fixture.sync(Some(&fixture.profile), &["--apply"])),
        "replace"
    );
    // Claude Code or the person edits another key afterwards.
    let applied = fs::read_to_string(&file).unwrap();
    let edited = applied.replacen(
        "\"model\": \"opus\"",
        "\"model\": \"sonnet\",\n  \"enabledPlugins\": {\"x@y\": true}",
        1,
    );
    assert_ne!(edited, applied);
    fs::write(&file, &edited).unwrap();
    assert_eq!(
        change(fixture.sync(Some(&fixture.profile), &["--apply"])),
        "unchanged"
    );
    assert_eq!(
        change(fixture.sync(Some(&fixture.profile), &["--undo"])),
        "removed"
    );
    let after = fs::read_to_string(&file).unwrap();
    let json: serde_json::Value = serde_json::from_str(&after).unwrap();
    assert_eq!(json["model"], "sonnet");
    assert_eq!(json["enabledPlugins"]["x@y"], true);
    assert!(!after.contains("govern hook"), "{after}");
}
