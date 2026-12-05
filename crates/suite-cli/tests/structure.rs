use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::symlink,
    path::Path,
    process::{Command, Output},
};

fn git(project: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(project)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", project)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn run(project: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_asuite"))
        .current_dir(project)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", project)
        .env("AGENTHUB_HOME", project.join("unused-hub"))
        .env("AGENT_SUITE_HOME", project.join("unused-suite"))
        .args(["structure", "check"])
        .args(args)
        .output()
        .unwrap()
}

fn rules(project: &Path, grow: &str) {
    fs::create_dir_all(project.join(".agenthub")).unwrap();
    fs::write(
        project.join(".agenthub/sdlc.toml"),
        format!(
            r#"mode = "advise"
required_checks = ["check (ubuntu-latest)", "check (macos-latest)"]

[structure]
roots = ["src"]
max_lines = 600
max_bytes = 65536
shared = []
baseline = "baseline.json"
grow = "{grow}"
"#
        ),
    )
    .unwrap();
}

#[test]
fn unconfigured_structure_check_prints_the_setup_snippet() {
    let directory = tempfile::tempdir().unwrap();
    let output = run(directory.path(), &[]);
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert_eq!(text.lines().count(), 1);
    assert!(text.contains("Structure rules are not configured."));
    assert!(text.contains("[structure] | roots ="));
    assert!(!directory.path().join("unused-suite").exists());
}

#[test]
fn structure_checks_tracked_files_without_following_links() {
    let temporary = tempfile::tempdir().unwrap();
    let project = temporary.path().join("project");
    let outside = temporary.path().join("outside");
    fs::create_dir_all(project.join("src/redirect")).unwrap();
    fs::create_dir(&outside).unwrap();
    git(&project, &["init", "--quiet"]);
    rules(&project, "warn");

    let over = "line\r\n".repeat(601);
    fs::write(project.join("src/old.rs"), &over).unwrap();
    fs::write(project.join("src/redirect/large.rs"), "initial").unwrap();
    fs::write(project.join("src/untracked.rs"), &over).unwrap();
    fs::write(outside.join("large.rs"), &over).unwrap();
    symlink(outside.join("large.rs"), project.join("src/link.rs")).unwrap();
    git(
        &project,
        &["add", "src/old.rs", "src/link.rs", "src/redirect/large.rs"],
    );
    fs::remove_file(project.join("src/redirect/large.rs")).unwrap();
    fs::remove_dir(project.join("src/redirect")).unwrap();
    symlink(&outside, project.join("src/redirect")).unwrap();

    fs::write(
        project.join("baseline.json"),
        r#"{"sizes":{"src/old.rs":{"lines":601,"bytes":3606}},"sharedNames":[]}"#,
    )
    .unwrap();
    let clean = run(
        temporary.path(),
        &["--project", project.to_str().unwrap(), "--json"],
    );
    assert!(
        clean.status.success(),
        "{}",
        String::from_utf8_lossy(&clean.stderr)
    );
    let report: Value = serde_json::from_slice(&clean.stdout).unwrap();
    assert_eq!(
        report,
        json!({"findings": [], "warnings": [], "skipped": ["shared-name", "cycle"]})
    );

    fs::write(project.join("src/old.rs"), format!("{over}last line")).unwrap();
    let warn = run(&project, &["--json"]);
    assert!(warn.status.success());
    let report: Value = serde_json::from_slice(&warn.stdout).unwrap();
    assert_eq!(report["warnings"][0]["kind"], "growth");
    assert_eq!(report["warnings"][0]["path"], "src/old.rs");
    assert!(
        report["warnings"][0]["detail"]
            .as_str()
            .unwrap()
            .starts_with("602 lines, 3615 bytes")
    );
    assert_eq!(report["findings"], json!([]));

    rules(&project, "refuse");
    let refuse = run(&project, &["--json"]);
    assert!(!refuse.status.success());
    let report: Value = serde_json::from_slice(&refuse.stdout).unwrap();
    assert_eq!(report["findings"][0]["kind"], "growth");
    assert_eq!(report["warnings"], json!([]));

    rules(&project, "warn");
    git(&project, &["add", "src/untracked.rs"]);
    let oversized = run(&project, &[]);
    assert!(!oversized.status.success());
    let text = String::from_utf8(oversized.stdout).unwrap();
    assert!(text.contains("finding size src/untracked.rs"));
    assert!(text.contains("Put the new code in its own module and wire it here."));
    assert!(text.contains("Skipped shared-name.") && text.contains("Skipped cycle."));
    assert!(!project.join("unused-suite").exists());
}
