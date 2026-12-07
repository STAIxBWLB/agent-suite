//! AC1 and AC3 over full runner outputs: compaction keeps every failing test
//! name, error line and exit code, and the full output stays readable.
use serde_json::{Value, json};
use std::{fs, path::Path, time::UNIX_EPOCH};
use suite_govern::hooks::post_tool_use;

/// Command, fixture, and the lines that must survive compaction. Each list
/// was written by hand from the fixture.
const RUNS: [(&str, &str, &[&str]); 4] = [
    (
        "cargo test",
        include_str!("fixtures/runners/full/cargo-test.txt"),
        &[
            "test module::case_077 ... FAILED",
            "---- module::case_077 stdout ----",
            "thread 'module::case_077' panicked at src/lib.rs:42:9:",
            "assertion `left == right` failed",
            "    module::case_077",
            "test result: FAILED. 149 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.05s",
            "error: test failed, to rerun pass `--lib`",
            "exit=101",
        ],
    ),
    (
        "bun test",
        include_str!("fixtures/runners/full/bun-test.txt"),
        &[
            "(fail) suite > case 40 [0.12ms]",
            "error: expect(received).toBe(expected)",
            "Expected: 2",
            "Received: 1",
            " 1 fail",
            "exit=1",
        ],
    ),
    (
        "python3 -m pytest -q",
        include_str!("fixtures/runners/full/pytest.txt"),
        &[
            "tests/test_bad.py .F.                                            [100%]",
            "_________________________________ test_broken __________________________________",
            "E       assert 2 == 3",
            "FAILED tests/test_bad.py::test_broken - assert 2 == 3",
            "========================= 1 failed, 299 passed in 1.23s =========================",
            "exit=1",
        ],
    ),
    (
        "npm install",
        include_str!("fixtures/runners/full/npm-install.txt"),
        &[
            "npm error code ERESOLVE",
            "npm error ERESOLVE unable to resolve dependency tree",
            "added 150 packages, and audited 151 packages in 3s",
            "exit=0",
        ],
    ),
];

#[test]
fn compaction_keeps_failures_errors_and_exit_codes_for_four_runners() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().canonicalize().unwrap();
    fs::create_dir(home.join("govern")).unwrap();
    fs::set_permissions(
        home.join("govern"),
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .unwrap();
    fs::write(
        home.join("govern/policy.toml"),
        "output_mode = \"enforce\"\n",
    )
    .unwrap();
    for (command, fixture, required) in RUNS {
        let input = json!({
            "hook_event_name": "PostToolUse",
            "tool_name": "Bash",
            "tool_input": {"command": command},
            "tool_response": {"stdout": fixture, "stderr": "", "interrupted": false, "isImage": false},
        });
        let output = post_tool_use(&home, &serde_json::to_vec(&input).unwrap(), UNIX_EPOCH);
        let output: Value = serde_json::from_slice(&output)
            .unwrap_or_else(|_| panic!("{command}: expected a compacted result"));
        let stdout = output["hookSpecificOutput"]["updatedToolOutput"]["stdout"]
            .as_str()
            .unwrap();
        assert!(stdout.len() < fixture.len(), "{command}: nothing compacted");
        let lines: Vec<&str> = stdout.lines().collect();
        for line in required {
            assert!(lines.contains(line), "{command}: dropped {line:?}");
        }
        // AC3: the saved output is the complete original.
        let (_, spill) = stdout.rsplit_once("Full Bash output (JSON): ").unwrap();
        let spill = Path::new(spill.trim_end().strip_suffix(']').unwrap());
        let saved: Value = serde_json::from_slice(&fs::read(spill).unwrap()).unwrap();
        assert_eq!(saved["stdout"], fixture);
    }
}

fn compacted(home: &Path, command: &str, stdout: &str) -> String {
    let input = json!({
        "hook_event_name": "PostToolUse",
        "tool_name": "Bash",
        "tool_input": {"command": command},
        "tool_response": {"stdout": stdout, "stderr": "", "interrupted": false, "isImage": false},
    });
    let output: Value = serde_json::from_slice(&post_tool_use(
        home,
        &serde_json::to_vec(&input).unwrap(),
        UNIX_EPOCH,
    ))
    .unwrap();
    output["hookSpecificOutput"]["updatedToolOutput"]["stdout"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[test]
fn git_log_keeps_the_newest_commits_and_every_hash() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().canonicalize().unwrap();
    fs::create_dir(home.join("govern")).unwrap();
    fs::set_permissions(
        home.join("govern"),
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .unwrap();
    fs::write(
        home.join("govern/policy.toml"),
        "output_mode = \"enforce\"\n",
    )
    .unwrap();
    // Newest first, as git prints it.
    let oneline: String = (0..300)
        .rev()
        .map(|n| format!("{:07x} change number {n}\n", 0x1000000 + n))
        .collect();
    let stdout = compacted(&home, "git log --oneline", &oneline);
    for n in (280..300).rev() {
        let line = format!("{:07x} change number {n}", 0x1000000 + n);
        assert!(
            stdout.lines().any(|kept| kept == line),
            "newest commit {n} dropped"
        );
    }
    assert!(
        !stdout.contains("change number 0\n"),
        "oldest commits kept instead"
    );

    let full: String = (0..60)
        .rev()
        .map(|n| {
            format!(
                "commit {:040x}\nAuthor: Fixture <fixture@example.invalid>\nDate:   Mon Dec 7 00:00:00 2026 +0000\n\n    change number {n}\n\n",
                n + 1
            )
        })
        .collect();
    let stdout = compacted(&home, "git log", &full);
    for n in 0..60 {
        assert!(
            stdout.contains(&format!("commit {:040x}", n + 1)),
            "hash {n} dropped"
        );
    }
    // Author and date lines past the protected head are dropped.
    assert!(stdout.matches("Author: Fixture").count() < 10);
}
