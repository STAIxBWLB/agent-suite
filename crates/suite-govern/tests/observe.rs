use serde_json::{Value, json};
use std::{fs, io::Write, path::Path};
use suite_govern::{Ledger, Sources, collect, load_and_collect, parse_date, report, status};

fn source(kind: &str, label: &str, path: &Path) -> String {
    format!(
        "[[source]]\nkind = {kind:?}\nlabel = {label:?}\npath = {:?}\n",
        path.to_str().unwrap()
    )
}

fn claude(id: usize, context: u32, cost: f64, private: &str) -> Value {
    json!({
        "type": "assistant", "sessionId": "private@example.invalid",
        "cwd": private, "timestamp": format!("2026-12-06T00:{:02}:{:02}Z", id / 60,id % 60),
        "costUSD": cost, "message": {
            "id": format!("id-{id}"), "stop_reason": "end_turn", "content": "private message", "usage": {
                "input_tokens": context, "output_tokens": 10, "cache_read_input_tokens": 0
            }
        }
    })
}

fn codex(input: u32, total: u32) -> Value {
    json!({"type":"event_msg","timestamp":"2026-12-06T00:00:00Z","payload":{
        "type":"token_count","info":{
            "last_token_usage":{"input_tokens":input,"cached_input_tokens":100,"output_tokens":20},
            "total_token_usage":{"input_tokens":total,"output_tokens":20}
        }
    }})
}

fn append(path: &Path, row: Value) {
    writeln!(
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap(),
        "{row}"
    )
    .unwrap();
}

#[test]
fn headline_shares_are_incremental_and_private() {
    let sandbox = tempfile::tempdir().unwrap();
    // SQLite NOFOLLOW also rejects symlinked ancestors, such as macOS /var.
    let actual_home = sandbox.path().join("actual-home");
    fs::create_dir(&actual_home).unwrap();
    let alias = sandbox.path().join("home-alias");
    std::os::unix::fs::symlink(&actual_home, &alias).unwrap();
    let home = alias.as_path();
    let transcript = home.join("transcript.jsonl");
    let rollout = home.join("rollout.jsonl");
    let threads = home.join("state_5.sqlite");
    let db = rusqlite::Connection::open(&threads).unwrap();
    db.execute_batch("CREATE TABLE threads(id TEXT, rollout_path TEXT)")
        .unwrap();
    db.execute(
        "INSERT INTO threads VALUES (?1,?2)",
        ["org-hidden", rollout.to_str().unwrap()],
    )
    .unwrap();
    for id in 0..204 {
        append(
            &transcript,
            claude(
                id,
                if id < 102 { 10 } else { 250_000 },
                if id < 200 { 1.0 } else { 25.0 },
                home.to_str().unwrap(),
            ),
        );
    }
    append(
        &transcript,
        claude(203, 250_000, 25.0, home.to_str().unwrap()),
    );
    append(&rollout, codex(450_000, 450_000));
    append(&rollout, codex(150_000, 600_000));
    let config = source("claude-transcript", "study", &transcript)
        + &source("codex-threads", "codex-study", &threads);
    let sources = Sources::parse(&config).unwrap();
    assert_eq!(collect(home, &sources).unwrap().added_calls, 206);
    assert_eq!(collect(home, &sources).unwrap().added_calls, 0);
    let ledger = Ledger::open(home).unwrap();
    let report = report(&ledger, None).unwrap();
    let json = serde_json::to_value(&report).unwrap();
    let headline = &json["headline"];
    assert_eq!(headline["claude_context_above_200k_call_share"], 0.5);
    assert_eq!(headline["claude_context_above_200k_cost_share"], 0.66);
    assert_eq!(headline["claude_after_200_cost_share"], 100.0 / 300.0);
    assert_eq!(headline["codex_context_above_400k_input_share"], 0.75);
    let status = status(&ledger, parse_date("2026-12-06").unwrap()).unwrap();
    for output in [
        report.markdown(),
        json.to_string(),
        status.markdown(),
        serde_json::to_string(&status).unwrap(),
        String::from_utf8_lossy(&fs::read(home.join("govern/ledger.db")).unwrap()).into_owned(),
    ] {
        for private in [
            "private@example.invalid",
            "org-hidden",
            "private message",
            home.to_str().unwrap(),
        ] {
            assert!(!output.contains(private));
        }
    }
}

#[test]
fn claude_counts_completed_usage_after_a_partial_collection() {
    let sandbox = tempfile::tempdir().unwrap();
    let home = sandbox.path();
    let transcript = home.join("transcript.jsonl");
    let sources = Sources::parse(&source("claude-transcript", "study", &transcript)).unwrap();
    let mut partial = claude(0, 1, 1.0, "fixture");
    partial["message"]["stop_reason"] = Value::Null;
    partial["message"]["usage"]["output_tokens"] = json!(2);
    append(&transcript, partial);
    let first = collect(home, &sources).unwrap();
    assert_eq!(first.sources[0].state, "ok");
    assert_eq!(first.added_calls, 0);

    append(&transcript, claude(0, 100, 5.0, "fixture"));
    assert_eq!(collect(home, &sources).unwrap().added_calls, 1);
    assert_eq!(collect(home, &sources).unwrap().added_calls, 0);
    let ledger = Ledger::open(home).unwrap();
    let report = serde_json::to_value(report(&ledger, None).unwrap()).unwrap();
    assert_eq!(report["tools"]["claude"]["input"], 100);
    assert_eq!(report["tools"]["claude"]["output"], 10);
}

#[test]
fn claude_quota_accepts_omitted_windows_and_resets() {
    let sandbox = tempfile::tempdir().unwrap();
    let home = sandbox.path();
    let tee = home.join("quota.json");
    let sources = Sources::parse(&source("claude-quota", "claude-tee", &tee)).unwrap();
    let now = parse_date("2026-12-06").unwrap();
    let ledger = Ledger::open(home).unwrap();
    for limits in [json!({"seven_day": {"used_percentage": 25}}), json!({})] {
        fs::write(
            &tee,
            json!({"at": 1796515200000_i64, "rate_limits": limits}).to_string(),
        )
        .unwrap();
        let collected = collect(home, &sources).unwrap();
        assert_eq!(collected.sources[0].state, "ok");
        let snapshot = serde_json::to_value(status(&ledger, now).unwrap()).unwrap();
        let quota = snapshot["quota"].as_array().unwrap();
        if limits.as_object().unwrap().is_empty() {
            assert!(quota.is_empty());
        } else {
            assert_eq!(
                quota.as_slice(),
                &[json!({
                    "tool": "claude", "account": "default", "source": "claude-tee",
                    "window": "week", "used": 0.25, "reset_ms": null, "pace": null,
                    "exhaustion_ms": null
                })]
            );
        }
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

#[test]
fn reads_tagged_quota_shapes_kimi_and_gateway_snapshots() {
    let sandbox = tempfile::tempdir().unwrap();
    let home = sandbox.path();
    let now = parse_date("2026-12-06T02:30:00Z").unwrap();
    let reset = parse_date("2026-12-06T05:00:00Z").unwrap();
    let ms = |t: std::time::SystemTime| {
        t.duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64
    };
    let at = ms(now);
    let reset = ms(reset);
    let tee = home.join("quota.json");
    let budget = home.join("budget.json");
    let kimi = home.join("kimi-sessions");
    let gateway = home.join("storage.sqlite");
    fs::write(
        &tee,
        json!({"at":at,"rate_limits":{"five_hour":{
            "used_percentage":75,"resets_at":reset/1000
        }}})
        .to_string(),
    )
    .unwrap();
    fs::write(
        &budget,
        json!({"budget":{"codex":{"windows":[{
        "id":"5h","kind":"native","used":0.25,"at":at,"resetsAt":reset,
        "stale":false,"source":"ignore user data"
    },{
        "id":"tokens","kind":"manual","used":0.90,"at":at
    },{
        "id":"week","kind":"manual","used":0.30,"at":at
    }]}},"gate":0.8})
        .to_string(),
    )
    .unwrap();
    for stream in ["main", "agent-0"] {
        let directory = kimi.join("session-1/agents").join(stream);
        fs::create_dir_all(&directory).unwrap();
        let wire = directory.join("wire.jsonl");
        append(&wire, json!({"type":"metadata","protocol_version":"1.5"}));
        append(
            &wire,
            json!({"type":"usage.record","agentId":"fixture-agent","time":at,"usageScope":"turn","usage":{
                "inputOther":50,"inputCacheRead":200,"inputCacheCreation":10,"output":20
            }}),
        );
    }
    let db = rusqlite::Connection::open(&gateway).unwrap();
    db.execute_batch("CREATE TABLE usage_history(id INTEGER PRIMARY KEY,timestamp TEXT,
        tokens_input INTEGER,tokens_cache_read INTEGER,tokens_cache_creation INTEGER,tokens_output INTEGER);
        INSERT INTO usage_history VALUES(1,'2026-12-06T00:00:00Z',20,2,3,4);").unwrap();
    let config = source("claude-quota", "claude-tee", &tee)
        + &source("ahub-budget", "hub-budget", &budget)
        + "budget_key = \"codex\"\n"
        + &source("kimi-sessions", "kimi-log", &kimi)
        + &source("gateway-history", "gateway-log", &gateway);
    let sources = Sources::parse(&config).unwrap();
    assert_eq!(collect(home, &sources).unwrap().added_calls, 3);
    assert_eq!(collect(home, &sources).unwrap().added_calls, 0);
    let ledger = Ledger::open(home).unwrap();
    let status = serde_json::to_value(status(&ledger, now).unwrap()).unwrap();
    assert_eq!(status["quota"][0]["pace"], 0.5);
    assert_eq!(status["quota"][1]["window"], "week");
    assert_eq!(status["quota"][1]["used"], 0.30);
    assert!(status["quota"][1]["pace"].is_null());
    assert!(status["quota"][1]["reset_ms"].is_null());
    assert!(status["quota"][1]["exhaustion_ms"].is_null());
    assert_eq!(status["quota"][2]["pace"], 1.5);
    assert_eq!(status["quota"].as_array().unwrap().len(), 3);
    assert!(status["quota"][0]["exhaustion_ms"].is_null());
    assert!(status["quota"][2]["exhaustion_ms"].as_i64().is_some());
    let report =
        serde_json::to_value(report(&ledger, Some(parse_date("2026-12-05").unwrap())).unwrap())
            .unwrap();
    assert_eq!(report["tools"]["kimi"]["cache_read"], 400);
    assert_eq!(report["tools"]["gateway"]["output"], 4);
}

#[test]
fn ledger_refuses_database_symlink_without_disclosing_its_target() {
    let sandbox = tempfile::tempdir().unwrap();
    let home = sandbox.path();
    fs::create_dir(home.join("govern")).unwrap();
    let target = home.join("private@example.invalid");
    fs::write(&target, "unchanged").unwrap();
    std::os::unix::fs::symlink(&target, home.join("govern/ledger.db")).unwrap();

    let error = Ledger::open(home).err().expect("refuse symlink");
    assert_eq!(
        error.to_string(),
        "govern ledger open failed: check directory permissions and database symlinks"
    );
    assert_eq!(fs::read_to_string(target).unwrap(), "unchanged");
}

#[test]
fn invalid_sources_file_marks_stored_sources_unknown() {
    let sandbox = tempfile::tempdir().unwrap();
    let home = sandbox.path();
    let tee = home.join("tee.json");
    fs::write(
        &tee,
        json!({"at": 1796515200000_i64, "rate_limits":{"seven_day":{"used_percentage":25.0}}})
            .to_string(),
    )
    .unwrap();
    fs::create_dir_all(home.join("govern")).unwrap();
    fs::write(
        home.join("govern/sources.toml"),
        source("claude-quota", "claude-tee", &tee),
    )
    .unwrap();
    let first = load_and_collect(home).unwrap();
    assert_eq!(first.sources[0].state, "ok");
    let now = parse_date("2026-12-06").unwrap();
    let ledger = Ledger::open(home).unwrap();
    let before = serde_json::to_value(status(&ledger, now).unwrap()).unwrap();
    assert_eq!(before["quota"].as_array().unwrap().len(), 1);
    drop(ledger);
    let mut invalid = source("claude-quota", "claude-tee", &tee);
    invalid.push_str(&source("claude-quota", "claude-tee", &tee));
    fs::write(home.join("govern/sources.toml"), invalid).unwrap();
    assert!(load_and_collect(home).is_err());
    let ledger = Ledger::open(home).unwrap();
    let after = serde_json::to_value(status(&ledger, now).unwrap()).unwrap();
    assert_eq!(after["quota"], json!([]));
    assert_eq!(after["sources"][0]["state"], "unknown");
    let cause = after["sources"][0]["cause"].as_str().unwrap();
    assert!(!cause.contains(home.to_str().unwrap()), "{cause}");
}

fn write_sources(home: &Path, text: &str) {
    fs::create_dir_all(home.join("govern")).unwrap();
    fs::write(home.join("govern/sources.toml"), text).unwrap();
}

#[test]
fn removed_declaration_or_file_marks_source_undeclared() {
    for delete_file in [false, true] {
        let sandbox = tempfile::tempdir().unwrap();
        let home = sandbox.path();
        let tee = home.join("tee.json");
        fs::write(
            &tee,
            json!({"at": 1796515200000_i64, "rate_limits":{"seven_day":{"used_percentage":25.0}}})
                .to_string(),
        )
        .unwrap();
        let transcript = home.join("transcript");
        append(&transcript, claude(0, 100, 1.0, "fixture"));
        let kept = source("claude-transcript", "kept", &transcript);
        write_sources(
            home,
            &format!("{kept}{}", source("claude-quota", "claude-tee", &tee)),
        );
        load_and_collect(home).unwrap();
        let now = parse_date("2026-12-06").unwrap();
        if delete_file {
            fs::remove_file(home.join("govern/sources.toml")).unwrap();
        } else {
            write_sources(home, &kept);
        }
        load_and_collect(home).unwrap();
        let ledger = Ledger::open(home).unwrap();
        let after = serde_json::to_value(status(&ledger, now).unwrap()).unwrap();
        assert_eq!(after["quota"], json!([]));
        for row in after["sources"].as_array().unwrap() {
            let undeclared = delete_file || row["label"] == "claude-tee";
            if undeclared {
                assert_eq!(row["state"], "unknown");
                assert_eq!(row["cause"], "source no longer declared");
            } else {
                assert_eq!(row["state"], "ok");
            }
        }
        drop(ledger);
        let outside = rusqlite::Connection::open(home.join("govern/ledger.db")).unwrap();
        let calls: i64 = outside
            .query_row("SELECT count(*) FROM calls", [], |row| row.get(0))
            .unwrap();
        assert_eq!(calls, 1, "stored calls stay");
    }
    // Declaring again resumes collection.
    let sandbox = tempfile::tempdir().unwrap();
    let home = sandbox.path();
    let transcript = home.join("transcript");
    append(&transcript, claude(0, 100, 1.0, "fixture"));
    let declared = source("claude-transcript", "study", &transcript);
    write_sources(home, &declared);
    load_and_collect(home).unwrap();
    write_sources(home, "");
    load_and_collect(home).unwrap();
    append(&transcript, claude(1, 100, 1.0, "fixture"));
    write_sources(home, &declared);
    let resumed = load_and_collect(home).unwrap();
    assert_eq!(resumed.sources[0].state, "ok");
    assert_eq!(resumed.added_calls, 1);
}

#[test]
fn settings_change_applies_to_new_rows_only() {
    let sandbox = tempfile::tempdir().unwrap();
    let home = sandbox.path();
    let transcript = home.join("transcript");
    let unpriced = |id| {
        let mut row = claude(id, 1_000_000, 0.0, "fixture");
        row.as_object_mut().unwrap().remove("costUSD");
        row
    };
    append(&transcript, unpriced(0));
    let base = source("claude-transcript", "study", &transcript);
    write_sources(
        home,
        &format!("{base}usd_per_million = [1.0, 0.0, 0.0, 0.0]\n"),
    );
    assert_eq!(load_and_collect(home).unwrap().added_calls, 1);
    append(&transcript, unpriced(1));
    write_sources(
        home,
        &format!("{base}usd_per_million = [2.0, 0.0, 0.0, 0.0]\n"),
    );
    let second = load_and_collect(home).unwrap();
    assert_eq!(second.sources[0].state, "ok");
    assert_eq!(second.added_calls, 1);
    append(&transcript, unpriced(2));
    write_sources(
        home,
        &format!("{base}account = \"other\"\nusd_per_million = [2.0, 0.0, 0.0, 0.0]\n"),
    );
    let third = load_and_collect(home).unwrap();
    assert_eq!(third.sources[0].state, "ok");
    assert_eq!(third.added_calls, 1);
    let outside = rusqlite::Connection::open(home.join("govern/ledger.db")).unwrap();
    let rows: Vec<(f64, String)> = outside
        .prepare("SELECT cost, account FROM calls ORDER BY at")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        rows,
        vec![
            (1.0, "default".to_owned()),
            (2.0, "default".to_owned()),
            (2.0, "other".to_owned())
        ]
    );
}

#[test]
fn report_keeps_history_of_undeclared_sources() {
    let sandbox = tempfile::tempdir().unwrap();
    let home = sandbox.path();
    let transcript = home.join("transcript");
    append(&transcript, claude(0, 100, 1.0, "fixture"));
    let tee = home.join("tee.json");
    fs::write(
        &tee,
        json!({"at": 1796515200000_i64, "rate_limits":{"seven_day":{"used_percentage":25.0}}})
            .to_string(),
    )
    .unwrap();
    write_sources(
        home,
        &(source("claude-transcript", "study", &transcript)
            + &source("claude-quota", "claude-tee", &tee)),
    );
    load_and_collect(home).unwrap();
    write_sources(home, "");
    load_and_collect(home).unwrap();
    let ledger = Ledger::open(home).unwrap();
    let report = report(&ledger, None).unwrap();
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(json["tools"]["claude"]["calls"], 1);
    assert_eq!(json["usage"][0]["source_ok"], false);
    assert!(report.markdown().contains("| false | 1 |"));
    let now = parse_date("2026-12-06").unwrap();
    let status = serde_json::to_value(status(&ledger, now).unwrap()).unwrap();
    assert_eq!(status["quota"], json!([]));
}

#[test]
fn in_place_header_edit_makes_wire_source_unknown() {
    let sandbox = tempfile::tempdir().unwrap();
    let home = sandbox.path();
    let wire = home.join("wire.jsonl");
    append(&wire, json!({"type":"metadata","protocol_version":"1.5"}));
    let record = |time: i64| {
        json!({"type":"usage.record","agentId":"fixture-agent","time":time,"usageScope":"turn",
            "usage":{"inputOther":50,"inputCacheRead":200,"inputCacheCreation":10,"output":20}})
    };
    append(&wire, record(1796515200000));
    let mut padded = record(1796515200500);
    padded["note"] = json!("x".repeat(400));
    append(&wire, padded);
    let sources = Sources::parse(&source("kimi-wire", "wire", &wire)).unwrap();
    assert_eq!(collect(home, &sources).unwrap().added_calls, 2);
    // The header lies outside the last 256 bytes before the cursor.
    // Same inode and size: rewrite the header in place, then append a record.
    let mut bytes = fs::read(&wire).unwrap();
    let at = bytes.windows(3).position(|w| w == b"1.5").unwrap();
    bytes[at..at + 3].copy_from_slice(b"9.9");
    let mut file = fs::OpenOptions::new().write(true).open(&wire).unwrap();
    file.write_all(&bytes).unwrap();
    drop(file);
    append(&wire, record(1796515201000));
    let result = collect(home, &sources).unwrap();
    assert_eq!(result.sources[0].state, "unknown");
    assert_eq!(result.added_calls, 0);
    let outside = rusqlite::Connection::open(home.join("govern/ledger.db")).unwrap();
    let calls: i64 = outside
        .query_row("SELECT count(*) FROM calls", [], |row| row.get(0))
        .unwrap();
    assert_eq!(calls, 2);
}

#[test]
fn redeclaring_label_with_another_kind_is_refused() {
    let sandbox = tempfile::tempdir().unwrap();
    let home = sandbox.path();
    let tee = home.join("tee.json");
    fs::write(
        &tee,
        json!({"at": 1796515200000_i64, "rate_limits":{"seven_day":{"used_percentage":25.0}}})
            .to_string(),
    )
    .unwrap();
    let transcript = home.join("transcript");
    append(&transcript, claude(0, 100, 1.0, "fixture"));
    write_sources(home, &source("claude-quota", "shared", &tee));
    load_and_collect(home).unwrap();
    write_sources(home, &source("claude-transcript", "shared", &transcript));
    for _ in 0..2 {
        let pass = load_and_collect(home).unwrap();
        assert_eq!(pass.sources[0].state, "unknown");
        assert_eq!(
            pass.sources[0].cause.as_deref(),
            Some("source kind changed")
        );
        assert_eq!(pass.added_calls, 0);
    }
    let ledger = Ledger::open(home).unwrap();
    let now = parse_date("2026-12-06").unwrap();
    let status = serde_json::to_value(status(&ledger, now).unwrap()).unwrap();
    assert_eq!(status["quota"], json!([]));
    assert_eq!(status["sources"][0]["cause"], "source kind changed");
}

#[test]
fn label_that_never_collected_takes_corrected_kind() {
    let sandbox = tempfile::tempdir().unwrap();
    let home = sandbox.path();
    let tee = home.join("tee.json");
    fs::write(
        &tee,
        json!({"at": 1796515200000_i64, "rate_limits":{"seven_day":{"used_percentage":25.0}}})
            .to_string(),
    )
    .unwrap();
    // Wrong kind first: a quota snapshot declared as a transcript fails.
    write_sources(home, &source("claude-transcript", "shared", &tee));
    assert_eq!(load_and_collect(home).unwrap().sources[0].state, "unknown");
    write_sources(home, &source("claude-quota", "shared", &tee));
    let pass = load_and_collect(home).unwrap();
    assert_eq!(pass.sources[0].state, "ok");
    let ledger = Ledger::open(home).unwrap();
    let now = parse_date("2026-12-06").unwrap();
    let status = serde_json::to_value(status(&ledger, now).unwrap()).unwrap();
    assert_eq!(status["quota"].as_array().unwrap().len(), 1);
    assert_eq!(status["sources"][0]["kind"], "claude-quota");
}

#[test]
fn second_pass_reads_appended_records_from_the_cursor() {
    let sandbox = tempfile::tempdir().unwrap();
    let home = sandbox.path();
    let wire = home.join("wire.jsonl");
    append(&wire, json!({"type":"metadata","protocol_version":"1.5"}));
    let record = |time: i64| {
        json!({"type":"usage.record","agentId":"fixture-agent","time":time,"usageScope":"turn",
            "usage":{"inputOther":50,"inputCacheRead":200,"inputCacheCreation":10,"output":20}})
    };
    // More than the BufReader capacity, so a misplaced position shows.
    let mut padded = record(1796515200000);
    padded["note"] = json!("x".repeat(20_000));
    append(&wire, padded);
    let sources = Sources::parse(&source("kimi-wire", "wire", &wire)).unwrap();
    assert_eq!(collect(home, &sources).unwrap().added_calls, 1);
    append(&wire, record(1796515201000));
    append(&wire, record(1796515202000));
    let second = collect(home, &sources).unwrap();
    assert_eq!(second.sources[0].state, "ok");
    assert_eq!(second.added_calls, 2);
    append(&wire, record(1796515203000));
    assert_eq!(collect(home, &sources).unwrap().added_calls, 1);
    let outside = rusqlite::Connection::open(home.join("govern/ledger.db")).unwrap();
    let calls: i64 = outside
        .query_row("SELECT count(*) FROM calls", [], |row| row.get(0))
        .unwrap();
    assert_eq!(calls, 4);
}

#[path = "observe/live_shapes.rs"]
mod live_shapes;
