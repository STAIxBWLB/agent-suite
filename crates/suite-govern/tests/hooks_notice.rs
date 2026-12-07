//! AC4: context and idle notices appear at most once per crossing.
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::Path,
    time::{Duration, UNIX_EPOCH},
};
use suite_govern::hooks::user_prompt_submit;

const T0: u64 = 1_796_515_200; // 2026-12-06T00:00:00Z

fn home(mode: &str) -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    let govern = root.path().join("govern");
    fs::create_dir(&govern).unwrap();
    fs::set_permissions(&govern, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(
        govern.join("policy.toml"),
        format!("notice_mode = {mode:?}\nidle_mode = {mode:?}\nnotice_tokens = 1000\n"),
    )
    .unwrap();
    root
}

fn assistant(transcript: &Path, id: &str, at: u64, context: u64) {
    let offset = at - T0;
    assert!(offset < 86_400);
    let time = format!(
        "2026-12-06T{:02}:{:02}:{:02}Z",
        offset / 3600,
        offset / 60 % 60,
        offset % 60
    );
    let row = json!({"type":"assistant","sessionId":"s1","timestamp":time,
        "message":{"id":id,"model":"m","stop_reason":"end_turn",
            "usage":{"input_tokens":context,"output_tokens":0}}});
    writeln!(
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(transcript)
            .unwrap(),
        "{row}"
    )
    .unwrap();
}

fn compact_boundary(transcript: &Path) {
    let row = json!({"type":"system","subtype":"compact_boundary","sessionId":"s1","uuid":"b1"});
    writeln!(
        fs::OpenOptions::new()
            .append(true)
            .open(transcript)
            .unwrap(),
        "{row}"
    )
    .unwrap();
}

fn prompt(home: &Path, transcript: &Path, at: u64) -> Option<String> {
    let input = json!({"hook_event_name":"UserPromptSubmit","session_id":"s1",
        "transcript_path":transcript,"cwd":"/","prompt":"private prompt"});
    let output = user_prompt_submit(
        home,
        &serde_json::to_vec(&input).unwrap(),
        UNIX_EPOCH + Duration::from_secs(at),
    );
    (!output.is_empty()).then(|| {
        serde_json::from_slice::<Value>(&output).unwrap()["systemMessage"]
            .as_str()
            .unwrap()
            .to_owned()
    })
}

#[test]
fn context_notice_appears_once_per_crossing() {
    let root = home("enforce");
    let transcript = root.path().join("t.jsonl");
    assistant(&transcript, "a", T0, 500);
    assert_eq!(prompt(root.path(), &transcript, T0 + 10), None);
    assistant(&transcript, "b", T0 + 20, 1500);
    let first = prompt(root.path(), &transcript, T0 + 30).unwrap();
    assert!(first.contains("/compact"), "{first}");
    assistant(&transcript, "c", T0 + 40, 1800);
    assert_eq!(prompt(root.path(), &transcript, T0 + 50), None);
    // After /compact the reading falls below the threshold, then crosses again.
    compact_boundary(&transcript);
    assistant(&transcript, "d", T0 + 60, 200);
    assert_eq!(prompt(root.path(), &transcript, T0 + 70), None);
    assistant(&transcript, "e", T0 + 80, 1200);
    assert!(prompt(root.path(), &transcript, T0 + 90).is_some());
}

#[test]
fn idle_notice_appears_once_per_idle_gap_above_threshold() {
    let root = home("enforce");
    let transcript = root.path().join("t.jsonl");
    assistant(&transcript, "a", T0, 1500);
    assert!(prompt(root.path(), &transcript, T0 + 10).is_some()); // crossing
    let idle = prompt(root.path(), &transcript, T0 + 10 + 3700).unwrap();
    assert!(idle.contains("fresh session"), "{idle}");
    assert!(!idle.contains("/compact"), "{idle}");
    assert_eq!(prompt(root.path(), &transcript, T0 + 10 + 3710), None);
}

#[test]
fn idle_below_threshold_and_shadow_stay_silent() {
    let root = home("enforce");
    let transcript = root.path().join("t.jsonl");
    assistant(&transcript, "a", T0, 100);
    assert_eq!(prompt(root.path(), &transcript, T0 + 10_000), None);

    let shadow = home("shadow");
    let transcript = shadow.path().join("t.jsonl");
    assistant(&transcript, "a", T0, 1500);
    assert_eq!(prompt(shadow.path(), &transcript, T0 + 10), None);
    let log = fs::read_to_string(shadow.path().join("govern/hooks.jsonl")).unwrap();
    assert!(log.contains("context_notice"));
    assert!(!log.contains("private prompt") && !log.contains("t.jsonl"));
}
