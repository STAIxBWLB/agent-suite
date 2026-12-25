use super::{Fixture, Value, find, home_snapshot, json};
use std::fs;
use suite_catalog::catalog::{Catalog, DEFAULT_CATALOG};

const MANIFEST: &str = include_str!("../../../../contracts/fixtures/arev.manifest.json");

#[test]
fn arev_mcp_is_opt_in_while_skill_and_console_stay_default() {
    let catalog = Catalog::parse(DEFAULT_CATALOG).unwrap();
    let tool = catalog.get("arev").unwrap();
    assert!(tool.include_in_all, "arev stays in install --all");
    let opted_out: Vec<_> = catalog
        .tools
        .iter()
        .filter(|tool| !tool.mcp_in_all)
        .map(|tool| tool.id.as_str())
        .collect();
    assert_eq!(opted_out, ["arev"]);

    let f = Fixture::new(DEFAULT_CATALOG);
    let manifest: Value = serde_json::from_str(MANIFEST).unwrap();
    let version = manifest["version"].as_str().unwrap().to_owned();
    let server = super::offline_release::lifecycle::SERVER.replace('\'', "'\\''");
    let data = json!({"name": "arev", "version": version, "mcp": {"tools": []}});
    f.stage_with(
        "arev",
        &version,
        &format!("exec python3 -I -u -c '{server}' '{data}'"),
        Some(manifest),
        |root| {
            let package = root.join("node_modules/@staix/agent-review");
            let skill = package.join("skills/arev-review");
            fs::create_dir_all(&skill).unwrap();
            fs::write(skill.join("SKILL.md"), "---\nname: arev-review\n---\n").unwrap();
            fs::create_dir_all(package.join("src/ui")).unwrap();
            fs::write(package.join("src/ui/plugin.ts"), "export {};\n").unwrap();
        },
    );
    f.checked(&["install", "arev", "--version", &version, "--json"]);
    fs::create_dir(f.home.join(".claude")).unwrap();
    let config = f.home.join(".claude.json");
    let original = r#"{ "custom": true }"#;
    fs::write(&config, original).unwrap();
    let hosts = ["sync", "--json", "--hosts", "claude,console"];
    let sync = |args: &[&str]| f.checked(&[&hosts[..], args].concat());
    let changes = |actions: &Value| -> Vec<(String, String)> {
        let mut rows: Vec<_> = actions
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["change"] != "unchanged")
            .map(|row| {
                (
                    row["target"].as_str().unwrap().to_owned(),
                    row["change"].as_str().unwrap().to_owned(),
                )
            })
            .collect();
        rows.sort();
        rows
    };
    let row = |target: &str, change: &str| (target.to_owned(), change.to_owned());

    let before = home_snapshot(f._temp.path());
    let expected = [row("console", "add"), row("skill:claude", "add")];
    assert_eq!(changes(&sync(&[])), expected);
    assert_eq!(changes(&sync(&["--tools", "all"])), expected);
    let named = sync(&["--tools", "arev"]);
    assert_eq!(find(&named, "claude", "arev")["change"], "add");
    assert!(
        home_snapshot(f._temp.path()) == before,
        "preview wrote files"
    );

    // Default apply leaves the host config alone and settles.
    assert_eq!(changes(&sync(&["--apply"])), expected);
    assert_eq!(fs::read_to_string(&config).unwrap(), original);
    assert_eq!(changes(&sync(&[])), []);

    // Naming the tool registers the server, and a default apply keeps it.
    assert_eq!(
        changes(&sync(&["--tools", "arev", "--apply"])),
        [row("claude", "add")]
    );
    let installed = fs::read(&config).unwrap();
    let parsed: Value = serde_json::from_slice(&installed).unwrap();
    assert_eq!(
        parsed["mcpServers"]["arev"]["args"],
        json!(["mcp-shim", "arev"])
    );
    assert_eq!(changes(&sync(&["--apply"])), []);
    assert_eq!(fs::read(&config).unwrap(), installed);

    // Default undo still restores the entry it owns.
    assert_eq!(
        changes(&sync(&["--undo"])),
        [
            row("claude", "removed"),
            row("console", "removed"),
            row("skill:claude", "removed"),
        ]
    );
    assert_eq!(fs::read_to_string(&config).unwrap(), original);

    // Without the field, default sync registers the server as before.
    let line = "mcp_in_all = false\n";
    assert_eq!(DEFAULT_CATALOG.matches(line).count(), 1);
    f.set_catalog(&DEFAULT_CATALOG.replace(line, ""));
    assert_eq!(find(&sync(&[]), "claude", "arev")["change"], "add");
}
