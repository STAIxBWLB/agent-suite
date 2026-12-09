use super::{append, claude, codex, source};
use serde_json::{Value, json};
use std::{fs, path::Path, time::SystemTime};
use suite_govern::{Ledger, Sources, collect, status};

const CLAUDE: &str = include_str!("../fixtures/live-shapes/claude.jsonl");
const CODEX: &str = include_str!("../fixtures/live-shapes/codex.jsonl");

fn threads(path: &Path, rollouts: &[&Path]) {
    let db = rusqlite::Connection::open(path).unwrap();
    db.execute_batch("CREATE TABLE threads(id TEXT, rollout_path TEXT)")
        .unwrap();
    for (id, rollout) in rollouts.iter().enumerate() {
        db.execute(
            "INSERT INTO threads VALUES (?1,?2)",
            (i64::try_from(id).unwrap(), rollout.to_str().unwrap()),
        )
        .unwrap();
    }
}

fn sources_status(home: &Path) -> (Value, String) {
    let status = status(&Ledger::open(home).unwrap(), SystemTime::now()).unwrap();
    let markdown = status.markdown();
    (
        serde_json::to_value(status).unwrap()["sources"].clone(),
        markdown,
    )
}

#[test]
fn current_usage_rows_survive_ignored_types_and_missing_rollouts() {
    let sandbox = tempfile::tempdir().unwrap();
    let home = sandbox.path();
    let projects = home.join("projects");
    fs::create_dir(&projects).unwrap();
    let transcript = projects.join("transcript.jsonl");
    fs::write(&transcript, CLAUDE).unwrap();
    for kind in [
        "private@example.invalid",
        "/fixture/private",
        &"x".repeat(65),
    ] {
        append(&transcript, json!({"type":kind}));
    }
    let codex_home = home.join("codex");
    fs::create_dir(&codex_home).unwrap();
    let rollout = codex_home.join("available.jsonl");
    fs::write(&rollout, CODEX).unwrap();
    let missing = codex_home.join("old/year/missing.jsonl");
    let db_path = codex_home.join("threads.sqlite");
    threads(&db_path, &[&missing, &rollout]);
    let sources = Sources::parse(
        &(source("claude-projects", "claude", &projects)
            + &source("codex-threads", "codex", &db_path)),
    )
    .unwrap();

    let first = collect(home, &sources).unwrap();
    assert_eq!(first.added_calls, 2);
    assert!(first.sources.iter().all(|source| source.state == "ok"));
    let (first_status, markdown) = sources_status(home);
    assert_eq!(
        first_status[0]["ignored_types"],
        json!({
            "<other>": 3, "api-request-blob": 1, "cost-state": 2,
            "data-flow-records": 1, "permission-mode": 1
        })
    );
    assert_eq!(
        first_status[1]["ignored_types"],
        json!({
            "inter_agent_communication_metadata": 1, "token_usage_record": 1, "user_message": 1, "world_state": 1
        })
    );
    assert_eq!(first_status[1]["missing_rollouts"], 1);
    assert!(markdown.contains("`token_usage_record` (1)"));
    assert!(markdown.contains("`cost-state` (2)"));
    assert!(markdown.contains("Missing rollouts: 1"));

    assert_eq!(collect(home, &sources).unwrap().added_calls, 0);
    assert_eq!(sources_status(home).0, first_status);
    let ledger = fs::read(home.join("govern/ledger.db")).unwrap();
    let json = first_status.to_string();
    for private in [
        "private@example.invalid",
        "/fixture/private",
        &"x".repeat(65),
    ] {
        assert!(!json.contains(private));
        assert!(!markdown.contains(private));
        assert!(
            !ledger
                .windows(private.len())
                .any(|bytes| bytes == private.as_bytes())
        );
    }

    fs::create_dir_all(missing.parent().unwrap()).unwrap();
    fs::write(&missing, "").unwrap();
    collect(home, &sources).unwrap();
    assert_eq!(sources_status(home).0[1]["missing_rollouts"], 0);
}

#[test]
fn malformed_usage_rolls_back_calls_and_ignored_counts() {
    let sandbox = tempfile::tempdir().unwrap();
    let home = sandbox.path();
    let claude = home.join("claude.jsonl");
    let rollout = home.join("codex.jsonl");
    fs::write(&claude, CLAUDE).unwrap();
    fs::write(&rollout, CODEX).unwrap();
    append(&claude, json!({"type":"assistant","message":{}}));
    append(
        &rollout,
        json!({"type":"event_msg","payload":{"type":"token_count","info":{}}}),
    );
    let sources = Sources::parse(
        &(source("claude-transcript", "claude", &claude)
            + &source("codex-rollout", "codex", &rollout)),
    )
    .unwrap();
    let pass = collect(home, &sources).unwrap();
    assert_eq!(pass.added_calls, 0);
    assert!(pass.sources.iter().all(|source| source.state == "unknown"
        && source.cause.as_deref() == Some("unknown record shape")));
    let (status, _) = sources_status(home);
    assert!(
        status
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row.get("ignored_types").is_none())
    );
}

#[test]
fn token_count_missing_info_rolls_back_the_source() {
    let sandbox = tempfile::tempdir().unwrap();
    let home = sandbox.path();
    let rollout = home.join("codex.jsonl");
    fs::write(&rollout, CODEX).unwrap();
    append(
        &rollout,
        json!({"type":"event_msg","payload":{"type":"token_count"}}),
    );
    let sources = Sources::parse(&source("codex-rollout", "codex", &rollout)).unwrap();

    let pass = collect(home, &sources).unwrap();
    assert_eq!(pass.added_calls, 0);
    assert_eq!(pass.sources[0].state, "unknown");
    assert_eq!(
        pass.sources[0].cause.as_deref(),
        Some("unknown record shape")
    );
    assert!(sources_status(home).0[0].get("ignored_types").is_none());

    let ledger = rusqlite::Connection::open(home.join("govern/ledger.db")).unwrap();
    let counts: (i64, i64) = ledger
        .query_row(
            "SELECT (SELECT count(*) FROM calls), (SELECT count(*) FROM source_ignored)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(counts, (0, 0));
}

#[test]
fn ignored_name_limit_is_per_source_across_passes() {
    let sandbox = tempfile::tempdir().unwrap();
    let home = sandbox.path();
    let transcript = home.join("claude.jsonl");
    for i in 0..64 {
        append(&transcript, json!({"type":format!("type-{i}")}));
    }
    let sources = Sources::parse(&source("claude-transcript", "claude", &transcript)).unwrap();
    collect(home, &sources).unwrap();
    append(&transcript, json!({"type":"type-64"}));
    append(&transcript, json!({"type":"type-0"}));
    collect(home, &sources).unwrap();
    let status = sources_status(home).0;
    let ignored = status[0]["ignored_types"].as_object().unwrap();
    assert_eq!(ignored.len(), 65);
    assert_eq!(ignored["type-0"], 2);
    assert_eq!(ignored["<other>"], 1);
    assert!(!ignored.contains_key("type-64"));
}

#[test]
fn thread_paths_keep_existing_boundaries_even_when_missing() {
    let sandbox = tempfile::tempdir().unwrap();
    let home = sandbox.path();
    let codex_home = home.join("codex");
    fs::create_dir(&codex_home).unwrap();
    let outside = home.join("outside.jsonl");
    append(&outside, codex(100, 100));
    let link = codex_home.join("escape");
    std::os::unix::fs::symlink(home, &link).unwrap();
    for invalid in [
        outside,
        home.join("missing.jsonl"),
        link.join("missing.jsonl"),
        codex_home.join("missing.txt"),
    ] {
        let db_path = codex_home.join("threads.sqlite");
        threads(&db_path, &[&invalid]);
        let sources = Sources::parse(&source("codex-threads", "codex", &db_path)).unwrap();
        let pass = collect(home, &sources).unwrap();
        assert_eq!(pass.sources[0].state, "unknown", "{invalid:?}");
        assert_eq!(
            pass.sources[0].cause.as_deref(),
            Some("rollout outside Codex home")
        );
        fs::remove_file(db_path).unwrap();
    }
}

#[test]
fn bad_source_discards_whole_pass_and_can_recover() {
    let sandbox = tempfile::tempdir().unwrap();
    let home = sandbox.path();
    let transcript = home.join("input");
    append(&transcript, claude(0, 100, 1.0, "fixture"));
    let clean = fs::read(&transcript).unwrap();
    append(
        &transcript,
        json!({"type":"assistant","message":{"stop_reason":"end_turn"}}),
    );
    let sources = Sources::parse(&source("claude-transcript", "broken", &transcript)).unwrap();
    let result = collect(home, &sources).unwrap();
    assert_eq!(result.added_calls, 0);
    assert_eq!(result.sources[0].state, "unknown");
    assert_eq!(
        result.sources[0].cause.as_deref(),
        Some("unknown record shape")
    );
    let outside = rusqlite::Connection::open(home.join("govern/ledger.db")).unwrap();
    assert_eq!(
        outside
            .query_row("SELECT count(*) FROM calls", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        0
    );
    fs::write(&transcript, clean).unwrap();
    assert_eq!(collect(home, &sources).unwrap().added_calls, 1);
}
