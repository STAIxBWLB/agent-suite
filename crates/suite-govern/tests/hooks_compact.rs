use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
    time::UNIX_EPOCH,
};
use suite_govern::hooks::post_tool_use;

const RUNS: [(&str, &str); 4] = [
    ("cargo test", include_str!("fixtures/runners/cargo.txt")),
    ("go test ./...", include_str!("fixtures/runners/go.txt")),
    ("pytest", include_str!("fixtures/runners/pytest.txt")),
    ("npm test", include_str!("fixtures/runners/jest.txt")),
];

fn policy(home: &Path, mode: &str) {
    fs::create_dir(home.join("govern")).unwrap();
    fs::set_permissions(
        home.join("govern"),
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .unwrap();
    fs::write(
        home.join("govern/policy.toml"),
        format!("output_mode = {mode:?}\n"),
    )
    .unwrap();
}

fn event<'a>(command: &str, fixture: &'a str) -> (Value, &'a str) {
    let (routine, diagnostics) = fixture.split_once('\n').unwrap();
    let progress = format!("{routine}\n").repeat(100);
    let output = json!({
        "hook_event_name": "PostToolUse",
        "tool_name": "Bash",
        "tool_input": {"command": command},
        "tool_response": {
            "stdout": format!("{progress}{diagnostics}{progress}test runner summary\n"),
            "stderr": "all stderr survives\n",
            "interrupted": false,
            "isImage": false,
        }
    });
    (output, diagnostics)
}

fn run(home: &Path, event: &Value) -> Vec<u8> {
    post_tool_use(home, &serde_json::to_vec(event).unwrap(), UNIX_EPOCH)
}

#[test]
fn compacted_runner_output_keeps_diagnostics_tail_and_complete_spill() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().canonicalize().unwrap();
    policy(&home, "enforce");
    for (command, fixture) in RUNS {
        let (input, diagnostics) = event(command, fixture);
        let output: Value = serde_json::from_slice(&run(&home, &input)).unwrap();
        let hook = &output["hookSpecificOutput"];
        assert_eq!(hook["hookEventName"], "PostToolUse");
        let replacement = &hook["updatedToolOutput"];
        let stdout = replacement["stdout"].as_str().unwrap();
        let original = &input["tool_response"];
        assert!(stdout.contains(diagnostics));
        assert!(stdout.contains("test runner summary\n"));
        assert!(stdout.contains("routine stdout lines"));
        assert!(stdout.len() < original["stdout"].as_str().unwrap().len() / 2);
        for field in ["stderr", "interrupted", "isImage"] {
            assert_eq!(replacement[field], original[field]);
        }

        let (_, spill) = stdout.rsplit_once("Full Bash output (JSON): ").unwrap();
        let spill = Path::new(spill.strip_suffix("]\n").unwrap());
        assert!(spill.starts_with(home.join("govern/out")));
        assert_eq!(
            fs::metadata(spill).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let saved: Value = serde_json::from_slice(&fs::read(spill).unwrap()).unwrap();
        assert_eq!(saved, *original);
    }
}

#[test]
fn shadow_reports_only_metrics_and_leaves_bash_output_unchanged() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path();
    policy(home, "shadow");
    let (input, _) = event(RUNS[0].0, RUNS[0].1);
    assert!(run(home, &input).is_empty());
    let stats = fs::read_to_string(home.join("govern/hooks.jsonl")).unwrap();
    let entry: Value = serde_json::from_str(&stats).unwrap();
    assert_eq!(entry["event"], "output_compaction");
    assert_eq!(entry["mode"], "shadow");
    assert!(entry["saved_bytes"].as_u64().unwrap() > 0);
    assert!(entry["dropped_lines"].as_u64().unwrap() > 0);
    assert!(!stats.contains("cargo test"));
    assert!(!stats.contains("duplicate"));
    assert!(!stats.contains(home.to_str().unwrap()));
    let out = home.join("govern/out");
    assert!(!out.exists() || fs::read_dir(out).unwrap().next().is_none());
}

#[test]
fn unsupported_events_and_failed_spill_leave_bash_output_unchanged() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path();
    policy(home, "enforce");
    let (mut input, _) = event(RUNS[0].0, RUNS[0].1);
    input["hook_event_name"] = "PostToolUseFailure".into();
    assert!(run(home, &input).is_empty());
    input["hook_event_name"] = "PostToolUse".into();
    input["tool_response"]["isImage"] = true.into();
    assert!(run(home, &input).is_empty());
    input["tool_response"]["isImage"] = false.into();
    input["tool_input"]["command"] = "git log --max-count=100".into();
    assert!(run(home, &input).is_empty());
    input["tool_input"]["command"] = RUNS[0].0.into();
    let external = tempfile::tempdir().unwrap();
    symlink(external.path(), home.join("govern/out")).unwrap();
    assert!(run(home, &input).is_empty());
    assert!(fs::read_dir(external.path()).unwrap().next().is_none());
}
