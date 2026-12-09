use super::{Fixture, account_policy, success};
use serde_json::{Value, json};

const OFF: &str = include_str!("../../../../contracts/govern-apply-v1/off.json");
const SHADOW: &str = include_str!("../../../../contracts/govern-apply-v1/shadow.json");
const ACCOUNT: &str = include_str!("../../../../contracts/govern-apply-v1/account-enforced.json");
const USER_MODEL: &str = include_str!("../../../../contracts/govern-apply-v1/user-model.json");

fn response(fixture: &Fixture, flags: &[&str]) -> Value {
    let mut args = vec![
        "govern",
        "plan",
        "claude",
        "--cwd",
        fixture.root.path().to_str().unwrap(),
    ];
    args.extend(flags);
    serde_json::from_slice(&success(fixture.asuite(&args))).unwrap()
}

#[test]
fn public_apply_matches_versioned_fixtures() {
    for (settings, flags, example) in [
        ("disabled = true", &["--apply"][..], OFF),
        ("", &["--apply", "--json"], SHADOW),
        ("account_mode = \"enforce\"", &["--apply"], ACCOUNT),
        (
            "account_mode = \"enforce\"\nmodel_mode = \"enforce\"",
            &["--apply", "--", "--model", "opus", "a prompt"],
            USER_MODEL,
        ),
    ] {
        let fixture = Fixture::new();
        let (_, account) = account_policy(&fixture, "claude", settings);
        if example == OFF {
            // The off response does not open a ledger or write a shadow log.
            std::fs::remove_file(fixture.suite.join("govern/ledger.db")).unwrap();
        }
        let mut expected: Value = serde_json::from_str(example).unwrap();
        if expected["account"].is_string() {
            expected["env"]["CLAUDE_CONFIG_DIR"] = json!(account);
        }
        assert_eq!(response(&fixture, flags), expected, "{settings}");
        assert_eq!(
            fixture.suite.join("govern/shadow.jsonl").is_file(),
            example != OFF
        );

        let mut legacy = vec!["--launcher"];
        if let Some(index) = flags.iter().position(|flag| *flag == "--") {
            legacy.extend(&flags[index..]);
        }
        assert_eq!(
            response(&fixture, &legacy),
            json!({ "env": expected["env"], "args": expected["args"] })
        );
    }
}

#[test]
fn apply_reports_no_account_for_a_caller_supplied_home() {
    let fixture = Fixture::new();
    account_policy(&fixture, "claude", "account_mode = \"enforce\"");
    let output = fixture
        .command(env!("CARGO_BIN_EXE_asuite"))
        .env("CLAUDE_CONFIG_DIR", fixture.root.path().join("user-home"))
        .args(["govern", "plan", "claude", "--cwd"])
        .arg(fixture.root.path())
        .arg("--apply")
        .output()
        .unwrap();
    let applied: Value = serde_json::from_slice(&success(output)).unwrap();
    assert_eq!(applied, serde_json::from_str::<Value>(SHADOW).unwrap());
}
