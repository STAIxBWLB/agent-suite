//! #165: exercise all four synthetic releases and check each bundled registration separately.

use semver::Version;
use suite_catalog::catalog::{Catalog, DEFAULT_CATALOG, Kind};

/// (tool id, producer repository, binary) from the #165 design table.
const RELEASES: [(&str, &str, &str); 4] = [
    ("ajob", "STAIxBWLB/agent-jobs", "ajob"),
    ("achan", "STAIxBWLB/agent-channels", "achan"),
    ("atask", "STAIxBWLB/agent-tasks", "atask"),
    ("abot", "STAIxBWLB/agent-bots", "abot"),
];

fn entry(id: &str, source: &str, binary: &str) -> String {
    format!(
        "[[tools]]\nid = \"{id}\"\nkind = \"release\"\nsource = \"{source}\"\nbinaries = [\"{binary}\"]\n\n"
    )
}

fn test_catalog() -> String {
    let mut text = String::from("version = 1\n\n");
    for (id, source, binary) in RELEASES {
        text.push_str(&entry(id, source, binary));
    }
    text
}

#[test]
fn test_catalog_resolves_four_release_tools() {
    let catalog = Catalog::parse(&test_catalog()).expect("test catalog parses");
    assert_eq!(catalog.tools.len(), RELEASES.len());
    for (id, source, binary) in RELEASES {
        let tool = catalog.get(id).unwrap_or_else(|| panic!("{id} resolves"));
        assert_eq!(tool.kind, Kind::Release, "{id} kind");
        assert_eq!(tool.source, source, "{id} source");
        assert_eq!(tool.binaries, [binary], "{id} binaries");
        assert!(tool.include_in_all, "old entries remain in bulk installs");
        assert!(tool.pin.is_none(), "{id} carries no placeholder pin");
        assert!(tool.mcp.is_none() && tool.console_plugin.is_none() && tool.skills.is_empty());
    }
}

#[test]
fn bundled_alean_is_an_opt_in_release_without_host_defaults() {
    let catalog = Catalog::parse(DEFAULT_CATALOG).unwrap();
    let tool = catalog.get("alean").unwrap();
    assert_eq!(tool.kind, Kind::Release);
    assert_eq!(tool.source, "STAIxBWLB/agent-lean");
    assert_eq!(tool.binaries, ["alean"]);
    assert_eq!(tool.pin, Some(semver::Version::new(0, 5, 0)));
    assert!(!tool.include_in_all);
    assert!(tool.instruction_block.is_none());
    assert!(tool.skills.is_empty() && tool.mcp.is_none() && tool.console_plugin.is_none());
}

fn assert_binary_release(id: &str, source: &str, pin: Version) {
    let catalog = Catalog::parse(DEFAULT_CATALOG).unwrap();
    let tool = catalog.get(id).unwrap();
    assert_eq!(tool.kind, Kind::Release);
    assert_eq!(tool.source, source);
    assert_eq!(tool.binaries, [id]);
    assert_eq!(tool.pin, Some(pin));
    assert!(!tool.include_in_all);
    assert!(tool.instruction_block.is_none());
    assert!(tool.skills.is_empty() && tool.mcp.is_none() && tool.console_plugin.is_none());
}

#[test]
fn bundled_achan_matches_the_published_manifest() {
    let catalog = Catalog::parse(DEFAULT_CATALOG).unwrap();
    let tool = catalog.get("achan").unwrap();
    let manifest = suite_catalog::manifest::Manifest::parse(include_bytes!(
        "../../../contracts/agent-channels-v0.1.5/manifest.json"
    ))
    .unwrap();
    assert_eq!(tool.kind, Kind::Release);
    assert_eq!(tool.source, "STAIxBWLB/agent-channels");
    assert_eq!(tool.binaries, ["achan"]);
    assert!(!tool.include_in_all && !tool.uses_mcp_shim());
    assert!(tool.skills.is_empty() && tool.instruction_block.is_none());
    assert_eq!(manifest.name.as_deref(), Some(tool.id.as_str()));
    let tools = &manifest.mcp.as_ref().unwrap().tools;
    assert_eq!(tools.len(), 6);
    assert!(tools.iter().all(|entry| matches!(
        entry,
        suite_catalog::manifest::McpTool::Detail {
            read_only: Some(true),
            ..
        }
    )));
    assert_eq!(tool.pin.as_ref(), Some(&manifest.version));
    assert_eq!(serde_json::json!(tool.mcp), serde_json::json!(manifest.mcp));
    assert_eq!(
        serde_json::json!(tool.console_plugin),
        serde_json::json!(manifest.console_plugin)
    );
}

#[test]
fn bundled_ajob_matches_the_published_manifest() {
    let catalog = Catalog::parse(DEFAULT_CATALOG).unwrap();
    let tool = catalog.get("ajob").unwrap();
    let manifest = suite_catalog::manifest::Manifest::parse(include_bytes!(
        "../../../contracts/agent-jobs-v0.5.0/manifest.json"
    ))
    .unwrap();
    assert_eq!(tool.kind, Kind::Release);
    assert_eq!(tool.source, "STAIxBWLB/agent-jobs");
    assert_eq!(tool.binaries, ["ajob"]);
    assert!(!tool.include_in_all && !tool.uses_mcp_shim());
    assert!(tool.skills.is_empty() && tool.instruction_block.is_none());
    assert!(manifest.console_plugin.is_some());
    assert_eq!(
        serde_json::json!(tool.console_plugin),
        serde_json::json!(manifest.console_plugin)
    );
    assert_eq!(tool.pin.as_ref(), Some(&manifest.version));
    assert_eq!(serde_json::json!(tool.mcp), serde_json::json!(manifest.mcp));
}

#[test]
fn bundled_abot_is_an_opt_in_release_without_host_defaults() {
    assert_binary_release("abot", "STAIxBWLB/agent-bots", Version::new(0, 2, 0));
}

#[test]
fn bundled_atask_is_an_opt_in_release_without_host_defaults() {
    assert_binary_release("atask", "STAIxBWLB/agent-tasks", Version::new(0, 2, 0));
}

#[test]
fn invalid_release_entries_fail_at_parse() {
    let base = test_catalog();
    let cases = [
        ("source without owner", entry("abad", "agent-bad", "abad")),
        (
            "duplicate binary",
            entry("ajob2", "STAIxBWLB/agent-jobs2", "ajob"),
        ),
        (
            "duplicate id",
            entry("ajob", "STAIxBWLB/agent-jobs", "ajob3"),
        ),
        (
            "reserved binary",
            entry("abad", "STAIxBWLB/agent-bad", "asuite"),
        ),
        (
            "unknown field",
            entry("abad", "STAIxBWLB/agent-bad", "abad") + "targets = [\"x\"]\n",
        ),
    ];
    for (name, extra) in cases {
        let text = format!("{base}{extra}");
        assert!(Catalog::parse(&text).is_err(), "{name} must be refused");
    }
    let wrong_version = base.replacen("version = 1", "version = 2", 1);
    assert!(
        Catalog::parse(&wrong_version).is_err(),
        "catalog version 2 must be refused"
    );
}
