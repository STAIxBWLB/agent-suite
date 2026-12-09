use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Command, Output},
};

const AGENTS: [&str; 5] = ["claude", "codex", "kimi", "qwen", "pi"];

struct Fixture {
    root: tempfile::TempDir,
    home: PathBuf,
    original: PathBuf,
    user_bin: PathBuf,
    suite: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let physical = root.path().canonicalize().unwrap();
        let home = physical.join("home");
        let user_bin = home.join(".local/bin");
        let original = physical.join("original");
        let suite = physical.join("suite");
        for directory in [&user_bin, &original] {
            fs::create_dir_all(directory).unwrap();
        }
        for tool in AGENTS {
            script(
                &original.join(tool),
                r#"printf '%s\n' "$0" "${TEST_MARKER-unset}" "${CLAUDE_CONFIG_DIR-unset}" "${CODEX_HOME-unset}" "$@""#,
            );
        }
        Self {
            root,
            home,
            original,
            user_bin,
            suite,
        }
    }

    fn command(&self, program: impl AsRef<Path>) -> Command {
        let mut command = Command::new(program.as_ref());
        command
            .env_clear()
            .env("HOME", &self.home)
            .env("AGENT_SUITE_HOME", &self.suite)
            .env("AGENTHUB_HOME", self.home.join(".agent-hub"))
            .env("TEST_MARKER", "marker")
            .env(
                "PATH",
                std::env::join_paths([&self.user_bin, &self.original]).unwrap(),
            )
            .current_dir(self.root.path());
        command
    }

    fn run(&self, program: impl AsRef<Path>, args: &[&str]) -> Output {
        self.command(program).args(args).output().unwrap()
    }

    fn asuite(&self, args: &[&str]) -> Output {
        self.run(env!("CARGO_BIN_EXE_asuite"), args)
    }

    fn sync(&self, mut flags: Vec<&str>) -> Output {
        let mut args = vec!["sync", "--hosts", "launchers", "--json"];
        args.append(&mut flags);
        self.asuite(&args)
    }
}

fn script(path: &Path, body: &str) {
    fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn success(output: Output) -> Vec<u8> {
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

#[test]
fn sync_previews_and_undo_restores_all_agent_command_resolution() {
    let fixture = Fixture::new();
    let preview = success(fixture.sync(vec![]));
    assert!(String::from_utf8_lossy(&preview).contains("\"add\""));
    assert!(!fixture.suite.exists());
    for tool in AGENTS {
        assert!(!fixture.user_bin.join(tool).exists());
    }
    success(fixture.sync(vec!["--apply"]));
    assert_eq!(
        fs::read_link(fixture.suite.join("bin/.asuite-govern-launcher")).unwrap(),
        Path::new("asuite")
    );
    success(fixture.asuite(&["govern", "off"]));
    for tool in AGENTS {
        assert!(fixture.user_bin.join(tool).is_symlink());
        let args = ["--model=literal", "hello world", "--", "--user-argument"];
        let direct = success(fixture.run(fixture.original.join(tool), &args));
        let wrapped = success(fixture.run(tool, &args));
        assert_eq!(direct, wrapped, "{tool}");
    }
    success(fixture.asuite(&["sync", "--undo", "--json"]));
    for tool in AGENTS {
        assert!(!fixture.user_bin.join(tool).is_symlink());
        assert_eq!(
            success(fixture.run(tool, &["restored"])),
            success(fixture.run(fixture.original.join(tool), &["restored"]))
        );
    }
}

#[test]
fn failing_planner_preserves_the_direct_launch() {
    let fixture = Fixture::new();
    success(fixture.sync(vec!["--tools", "claude", "--apply"]));
    let args = ["--model", "literal", "a prompt"];
    let ordinary = success(fixture.run(fixture.original.join("claude"), &args));

    // A missing ledger and then a malformed policy both cause the planner
    // to fail. The multicall launcher still invokes the original command.
    assert_eq!(success(fixture.run("claude", &args)), ordinary);
    fs::write(fixture.suite.join("govern/policy.toml"), "bad = [").unwrap();
    assert_eq!(success(fixture.run("claude", &args)), ordinary);
}

#[test]
fn foreign_launcher_links_are_refused_without_taking_ownership() {
    let fixture = Fixture::new();
    let target = fixture.user_bin.join("claude");
    let original = fixture.original.join("claude");
    symlink(&original, &target).unwrap();
    let preview = success(fixture.sync(vec!["--tools", "claude"]));
    assert!(String::from_utf8_lossy(&preview).contains("managed-entry-changed"));
    assert!(
        !fixture
            .sync(vec!["--tools", "claude", "--apply"])
            .status
            .success()
    );
    success(fixture.sync(vec!["--tools", "claude", "--undo"]));
    assert_eq!(fs::read_link(&target).unwrap(), original);
}

#[test]
fn real_planner_logs_shadow_and_applies_only_enforced_settings() {
    let fixture = Fixture::new();
    success(fixture.sync(vec!["--tools", "claude", "--apply"]));
    success(fixture.asuite(&["govern", "status", "--json"]));
    let govern = fixture.suite.join("govern");
    let config = govern.join("policy.toml");
    let settings = "[tool.claude]\nmodel = \"sonnet\"\neffort = \"high\"\n";
    fs::write(&config, settings).unwrap();
    let args = ["prompt text"];
    assert_eq!(
        success(fixture.run("claude", &args)),
        success(fixture.run(fixture.original.join("claude"), &args)),
    );
    let log = fs::read_to_string(govern.join("shadow.jsonl")).unwrap();
    let row: serde_json::Value = serde_json::from_str(log.trim()).unwrap();
    assert_eq!(row["model"], "sonnet");
    assert!(!log.contains(args[0]));

    fs::write(&config, format!("model_mode = \"enforce\"\n{settings}")).unwrap();
    let output = success(fixture.run("claude", &args));
    assert!(
        String::from_utf8_lossy(&output)
            .ends_with("--model\nsonnet\n--effort\nhigh\nprompt text\n")
    );
    let output = success(fixture.run("claude", &["--model=opus", "--effort=low", args[0]]));
    assert!(
        String::from_utf8_lossy(&output).ends_with("--model=opus\n--effort=low\nprompt text\n")
    );
    assert!(!String::from_utf8_lossy(&output).contains("sonnet"));
}

fn account_policy(fixture: &Fixture, tool: &str, settings: &str) -> (PathBuf, PathBuf) {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    let root = fixture.root.path().canonicalize().unwrap();
    let home = root.join("account");
    fs::create_dir(&home).unwrap();
    let tee = root.join("quota.json");
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    fs::write(
        &tee,
        serde_json::json!({"at":now.as_millis(), "rate_limits":{"five_hour":{
            "used_percentage":10, "resets_at": (now + Duration::from_secs(9000)).as_secs()
        }}})
        .to_string(),
    )
    .unwrap();
    let sources = suite_govern::Sources::parse(&format!(
        "[[source]]\nkind = \"claude-quota\"\nlabel = \"quota\"\naccount = \"work\"\npath = {tee:?}\n"
    )).unwrap();
    suite_govern::collect(&fixture.suite, &sources).unwrap();
    if tool != "claude" {
        // Seed quota for tools without a native quota source. Exercise routing
        // against a fresh ledger measurement for the tool under test.
        let ledger = rusqlite::Connection::open(fixture.suite.join("govern/ledger.db")).unwrap();
        assert_eq!(
            ledger.execute("UPDATE quota SET tool=?1", [tool]).unwrap(),
            1
        );
    }
    fs::write(
        fixture.suite.join("govern/policy.toml"),
        format!(
            "{settings}\n[tool.{tool}]\nmodel = \"sonnet\"\neffort = \"high\"\n\
            [[account]]\nlabel = \"work\"\ntool = \"{tool}\"\nhome = {home:?}\nallow = [\"repo\"]\n\
            [[repo]]\nid = \"repo\"\npaths = [{root:?}]\n"
        ),
    )
    .unwrap();
    (root, home)
}

#[test]
fn claude_launch_enforces_print_and_fresh_session_ids_but_preserves_resume() {
    let fixture = Fixture::new();
    success(fixture.sync(vec!["--tools", "claude", "--apply"]));
    let (_, account) = account_policy(
        &fixture,
        "claude",
        "account_mode = \"enforce\"\nmodel_mode = \"enforce\"",
    );
    let id = "6fa465cf-88cd-4d8c-9822-966d99770880";
    for args in [
        &["-p", "prompt"][..],
        &["-p", "update"],
        &["-p", "attach"],
        &["--print", "update"],
        &["--session-id", id, "prompt"],
    ] {
        let output = success(fixture.run("claude", args));
        let stdout = String::from_utf8(output).unwrap();
        let lines: Vec<_> = stdout.lines().collect();
        assert_eq!(lines[2], account.to_str().unwrap());
        assert_eq!(&lines[4..8], ["--model", "sonnet", "--effort", "high"]);
        assert_eq!(&lines[8..], args);
    }
    for resumed in [
        &["--resume", id][..],
        &["--cloud", id],
        &[&format!("--cloud={id}")],
        &["--teleport", id],
        &["--from-pr", "42"],
        &["--model", "sonnet", "attach", id],
        &["mcp", "list"],
    ] {
        assert_eq!(
            success(fixture.run("claude", resumed)),
            success(fixture.run(fixture.original.join("claude"), resumed)),
        );
    }
}

#[test]
fn kimi_resume_aliases_preserve_the_session_and_qwen_session_id_enforces_account() {
    for (tool, variable) in [("kimi", "KIMI_CODE_HOME"), ("qwen", "QWEN_HOME")] {
        let fixture = Fixture::new();
        script(
            &fixture.original.join(tool),
            &format!(r#"printf '%s\n' "${{{variable}-unset}}" "$@""#),
        );
        success(fixture.sync(vec!["--tools", tool, "--apply"]));
        let (_, account) = account_policy(&fixture, tool, "account_mode = \"enforce\"");
        let args = if tool == "kimi" {
            ["--session", "existing"]
        } else {
            ["--session-id", "new"]
        };
        if tool == "kimi" {
            assert_eq!(
                success(fixture.run(tool, &["prompt"])),
                format!("{}\nprompt\n", account.display()).into_bytes()
            );
            for flag in [args[0], "--resume", "-r", "fork", "session"] {
                let resumed = [flag, args[1]];
                assert_eq!(
                    success(fixture.run(tool, &resumed)),
                    success(fixture.run(fixture.original.join(tool), &resumed))
                );
            }
        } else {
            assert_eq!(
                success(fixture.run(tool, &args)),
                format!("{}\n--session-id\nnew\n", account.display()).into_bytes()
            );
            assert_eq!(
                success(fixture.run(tool, &["--mcp-config", "manual.json"])),
                format!("{}\n--mcp-config\nmanual.json\n", account.display()).into_bytes()
            );
        }
    }
}

#[test]
fn explicit_pi_and_kimi_profiles_keep_the_account_home() {
    for (tool, variable, flags) in [
        ("pi", "PI_CODING_AGENT_DIR", &["--agent-dir"][..]),
        ("kimi", "KIMI_CODE_HOME", &["--agent", "--agent-file"]),
    ] {
        let fixture = Fixture::new();
        script(
            &fixture.original.join(tool),
            &format!(r#"printf '%s\n' "${{{variable}-unset}}" "$@""#),
        );
        success(fixture.sync(vec!["--tools", tool, "--apply"]));
        let (_, account) = account_policy(&fixture, tool, "account_mode = \"enforce\"");
        for flag in flags {
            let argv = [*flag, "custom"];
            assert_eq!(
                success(fixture.run(tool, &argv)),
                success(fixture.run(fixture.original.join(tool), &argv))
            );
        }
        let control = if tool == "pi" {
            &["--session-dir", "storage"][..]
        } else {
            &["--prompt", "fork"][..]
        };
        let output = success(fixture.run(tool, control));
        assert!(String::from_utf8_lossy(&output).starts_with(account.to_str().unwrap()));
        let log = fs::read_to_string(fixture.suite.join("govern/shadow.jsonl")).unwrap();
        let presets = log
            .lines()
            .filter(|line| line.contains("home preset"))
            .count();
        assert_eq!(presets, flags.len(), "{log}");
    }
}

#[test]
fn codex_only_classifies_commands_in_command_position() {
    let fixture = Fixture::new();
    success(fixture.sync(vec!["--tools", "codex", "--apply"]));
    let (_, account) = account_policy(&fixture, "codex", "account_mode = \"enforce\"");
    for fresh in [
        &["exec", "-o", "resume", "prompt"][..],
        &["exec", "--output-last-message=fork", "prompt"],
        &["exec", "fork"],
        &["--", "resume"],
    ] {
        let output = success(fixture.run("codex", fresh));
        let stdout = String::from_utf8(output).unwrap();
        let lines: Vec<_> = stdout.lines().collect();
        assert_eq!(lines[3], account.to_str().unwrap());
        assert_eq!(&lines[4..], fresh);
    }
    for original in [
        &["-C", ".", "resume", "existing"][..],
        &["exec", "-o", "result", "resume", "existing"],
        &["fork", "existing"],
        &["login"],
    ] {
        assert_eq!(
            success(fixture.run("codex", original)),
            success(fixture.run(fixture.original.join("codex"), original)),
        );
    }
}

#[test]
fn sync_refuses_launcher_writes_inside_an_account_home_before_locking() {
    for suite_inside_account in [true, false] {
        let fixture = Fixture::new();
        let account = if suite_inside_account {
            fixture.suite.parent().unwrap()
        } else {
            &fixture.home
        };
        let govern = fixture.suite.join("govern");
        fs::create_dir_all(&govern).unwrap();
        let policy =
            format!("[[account]]\nlabel = \"work\"\ntool = \"claude\"\nhome = {account:?}\n");
        fs::write(govern.join("policy.toml"), &policy).unwrap();
        for flags in [vec!["--apply"], vec!["--undo"]] {
            let output = fixture.sync(flags);
            assert!(!output.status.success());
            let message = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                message.contains("govern state cannot be written inside an account home"),
                "{message}"
            );
            let next_step = if suite_inside_account {
                "set AGENT_SUITE_HOME"
            } else {
                "use a launcher user bin"
            };
            assert!(message.contains(next_step), "{message}");
            assert!(!fixture.suite.join(".lock").exists());
            assert!(!fixture.suite.join("bin").exists());
            assert!(!govern.join("launchers").exists());
            assert_eq!(fs::read_dir(&fixture.user_bin).unwrap().count(), 0);
            assert_eq!(
                fs::read_to_string(govern.join("policy.toml")).unwrap(),
                policy
            );
        }
    }
}

#[test]
fn claude_autocompact_flag_takes_precedence_over_enforced_context() {
    let fixture = Fixture::new();
    success(fixture.sync(vec!["--tools", "claude", "--apply"]));
    success(fixture.asuite(&["govern", "status", "--json"]));
    fs::write(
        fixture.suite.join("govern/policy.toml"),
        "context_mode = \"enforce\"\n[tool.claude]\ncompact_tokens = 50000\n",
    )
    .unwrap();
    script(
        &fixture.original.join("claude"),
        r#"printf '%s\n' "${CLAUDE_CODE_AUTO_COMPACT_WINDOW-unset}" "$@""#,
    );
    assert_eq!(
        success(fixture.run("claude", &["prompt"])),
        b"50000\nprompt\n",
    );
    for args in [
        &["--autocompact", "auto", "prompt"][..],
        &["--autocompact=64000", "prompt"][..],
    ] {
        assert_eq!(
            success(fixture.run("claude", args)),
            success(fixture.run(fixture.original.join("claude"), args)),
        );
    }
}

#[test]
fn empty_home_skips_adec_and_uses_local_account() {
    let fixture = Fixture::new();
    success(fixture.sync(vec!["--tools", "claude", "--apply"]));
    let (root, _) = account_policy(&fixture, "claude", "adec = true");
    let cwd = root.to_str().unwrap();
    let args = ["govern", "plan", "claude", "--cwd", cwd, "--json"];
    let local: serde_json::Value = serde_json::from_slice(&success(fixture.asuite(&args))).unwrap();
    assert_eq!(local["account"], "work");
    script(
        &fixture.suite.join("bin/adec"),
        "printf '%s' invoked > adec-called",
    );
    for adec_home in [None, Some("")] {
        let mut command = fixture.command(env!("CARGO_BIN_EXE_asuite"));
        command.env("HOME", "");
        if let Some(value) = adec_home {
            command.env("ADEC_HOME", value);
        }
        let output = success(command.args(args).output().unwrap());
        let local: serde_json::Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(local["account"], "work");
        assert!(!root.join("adec-called").exists());
    }
}

#[path = "govern_launchers/apply.rs"]
mod apply;
