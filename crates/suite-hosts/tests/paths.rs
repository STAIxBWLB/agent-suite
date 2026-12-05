use serde::Deserialize;
use std::{
    fs,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
};
use suite_hosts::{
    hosts::Scope,
    paths::{
        Environment, HostEnvironment, ResolveOptions, resolve_host_paths, resolve_skill_roots,
    },
};

#[derive(Deserialize)]
struct Family {
    cases: Vec<Case>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Case {
    id: String,
    host: String,
    env: Environment,
    file: String,
    suite_receipts: Option<String>,
    #[serde(default)]
    directory_links: Environment,
}

#[test]
fn tagged_host_paths_and_receipt_overrides() {
    for raw in [
        include_str!("../../../vendor/agent-hosts/fixtures/copies/agent-mem.json"),
        include_str!("../../../vendor/agent-hosts/fixtures/copies/agent-research.json"),
        include_str!("../../../vendor/agent-hosts/fixtures/copies/vault-mem.json"),
        include_str!("../../../vendor/agent-hosts/fixtures/v1/copilot.json"),
        include_str!("../../../vendor/agent-hosts/fixtures/v1/suite-managed.json"),
    ] {
        let family: Family = serde_json::from_str(raw).unwrap();
        for case in family.cases {
            let temporary = tempfile::tempdir().unwrap();
            let home = temporary.path().canonicalize().unwrap();
            let expand = |value: &str| value.replace("$FIXTURE", home.to_str().unwrap());
            let variables = case
                .env
                .into_iter()
                .map(|(key, value)| (key, expand(&value)))
                .collect();
            for (link, target) in case.directory_links {
                let link = PathBuf::from(expand(&link));
                let target = PathBuf::from(expand(&target));
                fs::create_dir_all(&target).unwrap();
                fs::create_dir_all(link.parent().unwrap()).unwrap();
                symlink(&target, &link).unwrap();
            }
            let workspace = home.join("workspace");
            let paths = resolve_host_paths(
                &HostEnvironment {
                    home: &home,
                    variables: &variables,
                },
                &ResolveOptions {
                    workspace: Some(&workspace),
                    hosts: &[&case.host],
                    scopes: if case.host == "agy" {
                        &[Scope::Project]
                    } else {
                        &[Scope::User]
                    },
                    ..ResolveOptions::default()
                },
            )
            .unwrap();
            if case.id == "jcode-empty-home" {
                // The tagged divergence table records the package refusal for these copies.
                assert_eq!(paths.refusals[0].code, "empty-override");
                assert!(!paths.paths.contains_key("jcode"));
                continue;
            }
            assert_eq!(
                paths.paths[&case.host],
                [PathBuf::from(expand(&case.file))],
                "{}",
                case.id
            );
            if let Some(expected) = case.suite_receipts {
                assert_eq!(
                    paths.suite_receipts,
                    Some(PathBuf::from(expand(&expected))),
                    "{}",
                    case.id
                );
            }
        }
    }
}

#[test]
fn kiro_home_uses_trim_presence_without_tilde_expansion() {
    let temporary = tempfile::tempdir().unwrap();
    let home = temporary.path().canonicalize().unwrap();
    let default = home.join(".kiro/settings/mcp.json");
    let override_root = home.join("kiro-override");
    let overridden = override_root.join("settings/mcp.json");

    for (setting, expected) in [
        (None, Some(&default)),
        (Some(String::new()), Some(&default)),
        (Some("  \t ".into()), Some(&default)),
        (Some(override_root.display().to_string()), Some(&overridden)),
        (
            Some(format!("  {}  ", override_root.display())),
            Some(&overridden),
        ),
        (Some("relative".into()), None),
        (Some("~".into()), None),
        (Some("~/relative".into()), None),
    ] {
        let variables: Environment = setting
            .iter()
            .map(|value| ("KIRO_HOME".into(), value.clone()))
            .collect();
        let paths = resolve_host_paths(
            &HostEnvironment {
                home: &home,
                variables: &variables,
            },
            &ResolveOptions {
                hosts: &["kiro"],
                ..ResolveOptions::default()
            },
        )
        .unwrap();
        if let Some(expected) = expected {
            assert_eq!(
                paths.paths["kiro"],
                std::slice::from_ref(expected),
                "{setting:?}"
            );
            assert!(paths.refusals.is_empty(), "{setting:?}");
        } else {
            assert!(!paths.paths.contains_key("kiro"), "{setting:?}");
            let [refusal] = paths.refusals.as_slice() else {
                panic!("{setting:?}: {:?}", paths.refusals);
            };
            assert_eq!(refusal.host, "kiro");
            assert_eq!(refusal.variable, "KIRO_HOME");
            assert_eq!(refusal.code, "relative-override");
        }
    }
}

#[test]
fn host_overrides_refuse_relative_roots_and_follow_managed_profile_redirects() {
    let temporary = tempfile::tempdir().unwrap();
    let home = temporary.path().canonicalize().unwrap();
    let variables = Environment::from([
        ("JCODE_HOME".into(), "".into()),
        ("COPILOT_HOME".into(), "relative".into()),
        ("QWEN_HOME".into(), "~/custom".into()),
        (
            "CLAUDE_CONFIG_DIR".into(),
            home.join("orca/claude-profiles/test/home")
                .display()
                .to_string(),
        ),
        (
            "ORCA_USER_DATA_PATH".into(),
            home.join("orca").display().to_string(),
        ),
        ("AGENT_SUITE_HOME".into(), "  relative  ".into()),
    ]);
    let env = HostEnvironment {
        home: &home,
        variables: &variables,
    };
    let paths = resolve_host_paths(&env, &ResolveOptions::default()).unwrap();
    assert_eq!(paths.paths["claude"], [home.join(".claude.json")]);
    assert!(
        paths.legacy_paths["claude"][0].ends_with("orca/claude-profiles/test/home/.claude.json")
    );
    assert_eq!(paths.paths["qwen"], [home.join("custom/settings.json")]);
    assert_eq!(
        paths
            .refusals
            .iter()
            .map(|refusal| refusal.code)
            .collect::<Vec<_>>(),
        ["relative-override", "empty-override"]
    );
    assert_eq!(
        paths.suite_receipt_refusal.unwrap().variable,
        "AGENT_SUITE_HOME"
    );
    let skills = resolve_skill_roots(&env, &ResolveOptions::default()).unwrap();
    assert_eq!(skills.roots["claude"], [home.join(".claude/skills")]);
    assert_eq!(skills.roots["qwen"], [home.join("custom/skills")]);
    assert!(!skills.roots.contains_key("copilot"));
    assert_eq!(
        skills.redirects[0].to,
        Path::new(&home).join(".claude/skills")
    );
}

#[test]
fn tagged_project_skill_hosts_append_the_workspace_root() {
    let temporary = tempfile::tempdir().unwrap();
    let home = temporary.path().canonicalize().unwrap();
    let workspace = home.join("workspace");
    let environment = HostEnvironment {
        home: &home,
        variables: &Environment::new(),
    };
    let hosts = ["agy", "kimi", "jcode", "claude"];
    let cases = [
        ("agy", ".gemini/antigravity-cli/skills", ".agents/skills"),
        ("kimi", ".kimi-code/skills", ".kimi-code/skills"),
        ("jcode", ".jcode/skills", ".jcode/skills"),
    ];

    for scopes in [
        &[Scope::User][..],
        &[Scope::Project],
        &[Scope::User, Scope::Project],
    ] {
        let result = resolve_skill_roots(
            &environment,
            &ResolveOptions {
                workspace: Some(&workspace),
                hosts: &hosts,
                scopes,
                ..ResolveOptions::default()
            },
        )
        .unwrap();
        assert!(result.refusals.is_empty());
        for (host, user, project) in cases {
            let expected: Vec<_> = scopes
                .iter()
                .map(|scope| match scope {
                    Scope::User => home.join(user),
                    Scope::Project => workspace.join(project),
                })
                .collect();
            assert_eq!(result.roots[host], expected);
        }
    }

    let relative = resolve_skill_roots(
        &environment,
        &ResolveOptions {
            workspace: Some(Path::new("../workspace/subdir/..")),
            hosts: &["agy"],
            scopes: &[Scope::Project],
            ..ResolveOptions::default()
        },
    )
    .unwrap();
    assert_eq!(
        relative.roots["agy"],
        [PathBuf::from("../workspace/.agents/skills")]
    );

    let result = resolve_skill_roots(
        &environment,
        &ResolveOptions {
            hosts: &hosts,
            scopes: &[Scope::User, Scope::Project],
            ..ResolveOptions::default()
        },
    )
    .unwrap();
    assert_eq!(result.roots["claude"], [home.join(".claude/skills")]);
    assert_eq!(result.refusals.len(), 3);
    for ((host, _, _), refusal) in cases.iter().zip(&result.refusals) {
        assert_eq!(refusal.host, *host);
        assert_eq!(refusal.code, "invalid-target");
        assert!(!result.roots.contains_key(*host));
    }
}

#[test]
fn kimi_overrides_use_literal_nonempty_absolute_paths() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().canonicalize().unwrap();
    let home = root.join("supplied-home");
    let real_home = root.join("environment-home");
    let override_dir = real_home.join("kimi ");
    let leading = format!(" {}", override_dir.display());
    for (value, base) in [
        ("", Some(home.join(".kimi-code"))),
        (" ", None),
        (leading.as_str(), None),
        (override_dir.to_str().unwrap(), Some(override_dir.clone())),
    ] {
        let environment = HostEnvironment {
            home: &home,
            variables: &Environment::from([
                ("HOME".into(), real_home.to_str().unwrap().into()),
                ("KIMI_CODE_HOME".into(), value.into()),
            ]),
        };
        let options = ResolveOptions {
            hosts: &["kimi"],
            ..ResolveOptions::default()
        };
        let mcp = resolve_host_paths(&environment, &options).unwrap();
        let skills = resolve_skill_roots(&environment, &options).unwrap();
        if let Some(base) = base {
            assert!(mcp.refusals.is_empty());
            assert!(skills.refusals.is_empty());
            assert_eq!(mcp.paths["kimi"], [base.join("mcp.json")]);
            assert_eq!(skills.roots["kimi"], [base.join("skills")]);
        } else {
            assert_eq!(mcp.refusals[0].code, "relative-override");
            assert_eq!(skills.refusals[0].code, "relative-override");
        }
    }
}
