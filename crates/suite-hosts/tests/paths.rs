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
