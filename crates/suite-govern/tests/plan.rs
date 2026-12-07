use serde_json::{json, to_value};
use std::{
    ffi::OsString,
    fs,
    os::unix::fs::PermissionsExt,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use suite_govern::{Ledger, Policy, Sources, ToolKind, collect, plan, plan_with_route};

#[test]
fn chooses_only_ready_allowed_accounts_for_the_most_specific_repository() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path();
    let repo = home.join("repo");
    let nested = repo.join("nested");
    fs::create_dir_all(&nested).unwrap();
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let at = now.as_millis();
    let reset = (now + Duration::from_secs(9000)).as_secs();
    let nearly_over = (now + Duration::from_secs(900)).as_secs();
    let mut sources = String::new();
    let mut accounts = String::new();
    for (label, used, reset, allow) in [
        ("best", 10, reset, r#"["nested"]"#),
        ("second", 75, reset, r#"["*"]"#),
        // At the outer repo, exhausted has a lower pace than second but no quota left.
        ("exhausted", 100, nearly_over, r#"["repo"]"#),
        ("unknown", 1, reset, r#"["nested"]"#),
        ("denied", 0, reset, r#"[]"#),
    ] {
        let path = home.join(format!("{label}.json"));
        fs::write(
            &path,
            json!({"at":at, "rate_limits":{
                "five_hour":{"used_percentage":used,"resets_at":reset}
            }})
            .to_string(),
        )
        .unwrap();
        sources.push_str(&format!(
            "[[source]]\nkind = \"claude-quota\"\nlabel = \"{label}\"\naccount = \"{label}\"\npath = {path:?}\n"
        ));
        let account_home = home.join(label);
        fs::create_dir(&account_home).unwrap();
        accounts.push_str(&format!(
            "[[account]]\nlabel = \"{label}\"\ntool = \"claude\"\nhome = {account_home:?}\nallow = {allow}\n"
        ));
    }
    collect(home, &Sources::parse(&sources).unwrap()).unwrap();
    fs::write(home.join("unknown.json"), "{}").unwrap();
    collect(home, &Sources::parse(&sources).unwrap()).unwrap();
    let policy = Policy::parse(&format!(
        "adec = true\n[tool.claude]\nmodel = \"claude-sonnet\"\neffort = \"high\"\n\
         [[repo]]\nid = \"repo\"\npaths = [{repo:?}]\n\
         [[repo]]\nid = \"nested\"\npaths = [{nested:?}]\n{accounts}"
    ))
    .unwrap();
    let ledger = Ledger::open_for_plan(home).unwrap();
    let local = plan(ToolKind::Claude, &nested, &policy, &ledger).unwrap();
    assert_eq!(local.account.as_deref(), Some("best"));
    assert_eq!(
        plan(ToolKind::Claude, &repo, &policy, &ledger)
            .unwrap()
            .account
            .as_deref(),
        Some("second")
    );
    assert_eq!(
        plan(ToolKind::Claude, home, &policy, &ledger)
            .unwrap()
            .account,
        None
    );
    let routed = plan_with_route(ToolKind::Claude, &nested, &policy, &ledger, |request| {
        assert_eq!(request["repoId"], "nested");
        assert_eq!(request["ledger"]["accounts"].as_array().unwrap().len(), 2);
        assert!(!request.to_string().contains(home.to_str().unwrap()));
        Some(json!({"tool":"claude","repoId":"nested","account":"denied","abstain":false}))
    })
    .unwrap();
    assert_eq!(routed.account.as_deref(), Some("best"));
    let routed = plan_with_route(ToolKind::Claude, &nested, &policy, &ledger, |_| {
        Some(json!({"tool":"claude","repoId":"nested","account":"second","abstain":false}))
    })
    .unwrap();
    assert_eq!(routed.account.as_deref(), Some("second"));
    let abstained = plan_with_route(ToolKind::Claude, &nested, &policy, &ledger, |_| {
        Some(json!({"tool":"claude","repoId":"nested","account":null,"abstain":true}))
    })
    .unwrap();
    assert!(abstained.account.is_none());
    assert!(
        abstained.reason.starts_with("adec placement abstained"),
        "{}",
        abstained.reason
    );
}

#[test]
fn shadow_enforce_and_explicit_overrides_keep_account_home_read_only() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path();
    let account = home.join("account");
    fs::create_dir(&account).unwrap();
    fs::set_permissions(&account, fs::Permissions::from_mode(0o500)).unwrap();
    let tee = home.join("tee");
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    fs::write(
        &tee,
        json!({"at":now.as_millis(),"rate_limits":{"five_hour":{
            "used_percentage":20,"resets_at":now.as_secs()+9000
        }}})
        .to_string(),
    )
    .unwrap();
    let sources = Sources::parse(&format!(
        "[[source]]\nkind = \"claude-quota\"\nlabel = \"current\"\naccount = \"work\"\npath = {tee:?}"
    )).unwrap();
    collect(home, &sources).unwrap();
    let ledger = Ledger::open_for_plan(home).unwrap();
    for mode in ["shadow", "enforce"] {
        let policy = Policy::parse(&format!(
            "account_mode = {mode:?}\nmodel_mode = {mode:?}\ncontext_mode = {mode:?}\n\
             subagent_mode = {mode:?}\nprofile_mode = {mode:?}\n\
             [tool.claude]\nmodel = \"sonnet\"\neffort = \"high\"\ncompact_tokens = 50000\n\
             subagent_model = \"haiku\"\nmcp_profile = \"minimal\"\n\
             [mcp.minimal]\n\
             [[account]]\nlabel = \"work\"\ntool = \"claude\"\nhome = {account:?}\nallow = [\"work\"]\n\
             [[repo]]\nid = \"work\"\npaths = [{home:?}]"
        )).unwrap();
        let mut proposal = plan(ToolKind::Claude, home, &policy, &ledger).unwrap();
        assert_eq!(proposal.account.as_deref(), Some("work"));
        assert!(
            !to_value(&proposal)
                .unwrap()
                .to_string()
                .contains(account.to_str().unwrap())
        );
        let launch = to_value(proposal.overrides(&policy, &[], |_| false).unwrap()).unwrap();
        if mode == "shadow" {
            assert_eq!(launch, json!({"env": {}, "args": []}));
        } else {
            assert_eq!(
                launch["env"]["CLAUDE_CONFIG_DIR"],
                account.to_str().unwrap()
            );
            assert_eq!(launch["env"]["CLAUDE_CODE_AUTO_COMPACT_WINDOW"], "50000");
            assert_eq!(launch["env"]["CLAUDE_CODE_SUBAGENT_MODEL"], "haiku");
            assert_eq!(
                launch["args"],
                json!(["--model", "sonnet", "--effort", "high"])
            );
        }
        let mcp_args = ["--mcp-config", "manual.json"].map(OsString::from);
        assert_eq!(
            proposal.mcp_config(&policy, &[]).is_some(),
            mode == "enforce"
        );
        assert!(proposal.mcp_config(&policy, &mcp_args).is_none());
        assert_eq!(
            to_value(proposal.overrides(&policy, &mcp_args, |_| false).unwrap()).unwrap(),
            launch
        );
        let user_args = [
            "--model=opus",
            "--effort",
            "low",
            "--mcp-config",
            "manual.json",
        ]
        .map(OsString::from);
        let launch = to_value(
            proposal
                .overrides(&policy, &user_args, |key| key == "CLAUDE_CONFIG_DIR")
                .unwrap(),
        )
        .unwrap();
        assert!(launch["env"].get("CLAUDE_CONFIG_DIR").is_none());
        assert_eq!(launch["args"], json!([]));
        assert!(proposal.reason.starts_with("home preset"));
        assert!(proposal.mcp_config(&policy, &user_args).is_none());
        let resumed = ["--resume", "old"].map(OsString::from);
        let launch = to_value(proposal.overrides(&policy, &resumed, |_| false).unwrap()).unwrap();
        assert_eq!(launch, json!({"env": {}, "args": []}));
    }
    assert!(fs::read_dir(&account).unwrap().next().is_none());
}
