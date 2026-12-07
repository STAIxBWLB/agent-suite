use super::{Home, VALUE_ONE, fs};
use serde_json::json;
use std::{
    fs::OpenOptions,
    io::Write,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

const CREDIT: &str = "api/grant";
fn set_credit(home: &mut Home, provider: &str, extra: &[&str]) {
    let mut args = vec![
        "set",
        CREDIT,
        "--kind",
        "value",
        "--provider",
        provider,
        "--credit-account",
        "grant",
        "--apply",
    ];
    args.extend(extra);
    home.ok(&args, VALUE_ONE.as_bytes());
}

fn append_spend(file: &Path, id: &str, timestamp: &str, cost: Option<f64>) {
    let mut row = json!({"type":"assistant","timestamp":timestamp,"sessionId":"session",
        "message":{"id":id,"stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}});
    if let Some(cost) = cost {
        row["costUSD"] = json!(cost);
    }
    writeln!(
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(file)
            .unwrap(),
        "{row}"
    )
    .unwrap();
}

#[test]
fn overflow_checks_exhaustion_expiry_and_monthly_credit_spend_before_exec() {
    for (provider, tool) in [("anthropic", "claude"), ("openai", "codex")] {
        let probe = if provider == "anthropic" {
            r#"printf %s "$ANTHROPIC_API_KEY""#
        } else {
            r#"printf %s "$OPENAI_API_KEY""#
        };
        let exec = &["exec", "--overflow-credit", CREDIT, "--", "sh", "-c", probe];
        let mut h = Home::new();
        let govern = h.suite().join("govern");
        fs::create_dir(&govern).unwrap();
        let quota = h.root.join("quota");
        let grants = h.root.join("credits");
        let calls = h.root.join("calls");
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let reset = now.as_millis() + 3_600_000;
        let update_quota = |used: f64| {
            fs::write(
                &quota,
                json!({"budget":{tool:{"windows":[{"id":"5h","at":now.as_millis() as u64,
                "resetsAt":reset as u64,"used":used}]}}})
                .to_string(),
            )
            .unwrap();
        };
        update_quota(1.0);
        fs::write(
            &grants,
            r#"[{"balance":100,"expires":"2099-12-31T00:00:00Z"}]"#,
        )
        .unwrap();
        let timestamp: String = rusqlite::Connection::open_in_memory()
            .unwrap()
            .query_row("SELECT strftime('%Y-%m-%dT%H:%M:%SZ','now')", [], |r| {
                r.get(0)
            })
            .unwrap();
        append_spend(&calls, "past", "2000-01-01T00:00:00Z", Some(100.0));
        append_spend(&calls, "first", &timestamp, Some(49.0));
        let config = format!(
            "account_mode='enforce'\n[[repo]]\nid='repo'\npaths=[{:?}]\n\
            [[account]]\nlabel='sub'\ntool='{tool}'\nhome={:?}\nallow=['repo']",
            std::env::current_dir().unwrap(),
            h.root.join("h")
        );
        let policy = govern.join("policy.toml");
        fs::write(&policy, &config).unwrap();
        fs::write(govern.join("sources.toml"), format!(
            "[[source]]\nkind='ahub-budget'\nlabel='usage'\naccount='sub'\nbudget_key='{tool}'\npath={quota:?}\n\
             [[source]]\nkind='credits'\nlabel='balance'\naccount='grant'\npath={grants:?}\n\
             [[source]]\nkind='claude-transcript'\nlabel='spend'\naccount='grant'\npath={calls:?}"
        )).unwrap();

        set_credit(&mut h, provider, &["--monthly-cap-usd", "50"]);
        assert!(h.fails(exec).contains("overflow disabled"));
        fs::write(&policy, format!("overflow_mode='enforce'\n{config}")).unwrap();
        set_credit(&mut h, provider, &[]);
        let listing: serde_json::Value =
            serde_json::from_str(&h.ok(&["list", "--json"], b"")).unwrap();
        assert_eq!(listing[0]["credit"]["monthly_cap_usd"], 0.0);
        assert!(h.fails(exec).contains("no positive monthly cap"));
        set_credit(
            &mut h,
            provider,
            &["--monthly-cap-usd", "50", "--expires", "2000-01-01"],
        );
        assert!(h.fails(exec).contains("credential expired"));
        set_credit(&mut h, provider, &["--monthly-cap-usd", "50"]);
        update_quota(0.99);
        assert!(
            h.fails(exec)
                .contains("subscription quota is not exhausted")
        );
        update_quota(1.0);
        let funded = fs::read(&grants).unwrap();
        for (snapshot, reason) in [
            ("[]", "no current grant data"),
            (
                r#"[{"balance":50,"expires":"2000-01-01T00:00:00Z"}]"#,
                "grant expired",
            ),
            (
                r#"[{"balance":0,"expires":"2099-12-31T00:00:00Z"}]"#,
                "grant balance is zero",
            ),
            (
                r#"[{"balance":50,"expires":"2099-12-31T00:00:00Z"},{"balance":50,"expires":"2099-12-30T00:00:00Z"}]"#,
                "ambiguous grant",
            ),
        ] {
            fs::write(&grants, snapshot).unwrap();
            assert!(h.fails(exec).contains(reason), "{reason}");
        }
        fs::write(&grants, funded).unwrap();
        assert_eq!(h.get(exec), VALUE_ONE);
        append_spend(&calls, "second", &timestamp, Some(1.0));
        assert!(
            h.fails(exec)
                .contains("spend this UTC month reached the cap")
        );
        append_spend(&calls, "third", &timestamp, Some(0.5));
        assert!(
            h.fails(exec)
                .contains("spend this UTC month reached the cap")
        );
        set_credit(&mut h, provider, &["--monthly-cap-usd", "100"]);
        append_spend(&calls, "unpriced", &timestamp, None);
        assert!(h.fails(exec).contains("unpriced calls this UTC month"));
        h.assert_no_leak();
    }
}
