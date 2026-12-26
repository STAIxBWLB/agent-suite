//! Undo gives back the host file from before Suite's first registration, in
//! any order and after any number of replacements.

use super::{
    Fixture, Value, achan,
    ajob::{self, sync},
    json,
};
use std::{fs, os::unix::fs::PermissionsExt, path::PathBuf};

#[path = "undo_origin/remaining.rs"]
mod remaining;

const ORDERS: [&[&str]; 3] = [&["achan,ajob"], &["achan", "ajob"], &["ajob", "achan"]];

type Start = Option<&'static str>;

/// The two host files before Suite, each with the content it starts from.
const STARTS: [(Start, Start); 7] = [
    (None, None),
    (Some("{ \"custom\": true }\r\n"), Some("# keep")),
    (Some("{ \"mcpServers\": {} }\n"), Some("[mcp_servers]\n")),
    (
        Some("{\"mcpServers\": {\"foreign\": {\"command\": \"keep\"}}}"),
        Some("[mcp_servers.foreign]\ncommand = \"keep\""),
    ),
    (Some("{}"), Some("")),
    (Some("{\n  }\n"), Some("  [features]\n  web = true\n")),
    (
        Some("{\n  \"mcpServers\": {\n  }\n}"),
        Some("[features]\nweb = true"),
    ),
];

struct Hosts {
    f: Fixture,
}

impl Hosts {
    fn new() -> Self {
        let f = ajob::installed();
        f.stage(
            "achan",
            "0.1.1",
            "exit 0",
            Some(serde_json::from_str(achan::MANIFEST).unwrap()),
        );
        f.checked(&["install", "achan", "--version", "0.1.1", "--json"]);
        Self { f }
    }

    fn files(&self) -> [PathBuf; 2] {
        [".claude.json", ".codex/config.toml"].map(|file| self.f.home.join(file))
    }

    fn start(&self, start: (Option<&str>, Option<&str>)) {
        for (file, text) in self.files().iter().zip([start.0, start.1]) {
            match text {
                Some(text) => {
                    fs::write(file, text).unwrap();
                    fs::set_permissions(file, fs::Permissions::from_mode(0o640)).unwrap();
                }
                None if file.exists() => fs::remove_file(file).unwrap(),
                None => {}
            }
        }
    }

    /// Round 0 registers both tools without a workspace. Every later round
    /// replaces both with a workspace of its own.
    fn workspace(&self, round: usize) -> &'static str {
        let root = self.f.home.join(format!("workspace-{round}"));
        fs::create_dir_all(&root).unwrap();
        let (tables, change) = if round == 0 {
            (String::new(), "add")
        } else {
            let tables = ["achan", "ajob"]
                .map(|id| format!("[tools.{id}]\nworkspace = {}\n", json!(root)))
                .concat();
            (tables, "replace")
        };
        fs::write(self.f.store.home().join("config.toml"), tables).unwrap();
        change
    }

    fn apply(&self, round: usize) {
        let change = self.workspace(round);
        let actions = sync(&self.f, &["--tools", "achan,ajob", "--apply"]);
        assert_eq!(actions.as_array().unwrap().len(), 4, "{actions}");
        assert!(
            actions
                .as_array()
                .unwrap()
                .iter()
                .all(|action| action["change"] == change),
            "{actions}"
        );
    }

    fn undo(&self, order: &[&str]) {
        for tools in order {
            sync(&self.f, &["--tools", tools, "--undo"]);
        }
    }

    fn contents(&self) -> [Option<String>; 2] {
        self.files().map(|file| {
            file.exists().then(|| {
                assert_eq!(
                    fs::metadata(&file).unwrap().permissions().mode() & 0o777,
                    0o640
                );
                fs::read_to_string(file).unwrap()
            })
        })
    }

    fn assert_start(&self, start: (Start, Start), case: &str) {
        let expected = [start.0, start.1].map(|text| text.map(str::to_owned));
        assert_eq!(self.contents(), expected, "{case}");
    }

    fn entry_receipts(&self) -> Vec<PathBuf> {
        fs::read_dir(self.f.store.home().join("receipts"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                let name = path.file_name().unwrap().to_str().unwrap();
                name.starts_with("entry-") && name.ends_with(".json")
            })
            .collect()
    }

    /// Rewrite the entry receipts as Suite 0.1.46 and older wrote them.
    fn drop_origins(&self) {
        let paths = self.entry_receipts();
        assert_eq!(paths.len(), 4);
        for path in paths {
            let mut receipt: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            assert!(receipt.as_object_mut().unwrap().remove("origin").is_some());
            fs::write(&path, serde_json::to_vec(&receipt).unwrap()).unwrap();
        }
    }
}

#[test]
fn undo_restores_the_files_from_before_suite() {
    let hosts = Hosts::new();
    for start in STARTS {
        for rounds in 1..=3 {
            for order in ORDERS {
                hosts.start(start);
                (0..rounds).for_each(|round| hosts.apply(round));
                hosts.undo(order);
                hosts.assert_start(start, &format!("{start:?} {rounds} {order:?}"));
            }
        }
    }
}

#[test]
fn undo_keeps_what_others_added_to_a_container_suite_made() {
    let hosts = Hosts::new();
    hosts.start((None, None));
    hosts.apply(0);
    hosts.apply(1);
    let [claude, codex] = hosts.files();
    let mut value: Value = serde_json::from_slice(&fs::read(&claude).unwrap()).unwrap();
    value["mcpServers"]["foreign"] = json!({"command": "keep"});
    fs::write(&claude, serde_json::to_vec(&value).unwrap()).unwrap();
    let text = fs::read_to_string(&codex).unwrap();
    fs::write(
        &codex,
        format!("{text}[mcp_servers.foreign]\ncommand = \"keep\"\n"),
    )
    .unwrap();
    hosts.undo(&["achan", "ajob"]);
    let value: Value = serde_json::from_slice(&fs::read(&claude).unwrap()).unwrap();
    assert_eq!(
        value,
        json!({"mcpServers": {"foreign": {"command": "keep"}}})
    );
    let value: Value = toml::from_str(&fs::read_to_string(&codex).unwrap()).unwrap();
    assert_eq!(
        value,
        json!({"mcp_servers": {"foreign": {"command": "keep"}}})
    );
}

#[test]
fn receipts_of_released_versions_load_and_undo_as_before() {
    let hosts = Hosts::new();
    let start = STARTS[1];
    hosts.start(start);
    hosts.apply(0);
    hosts.drop_origins();
    hosts.undo(&["achan,ajob"]);
    hosts.assert_start(start, "one apply");

    // A replacement by an older version recorded the container as its own start,
    // so its receipts keep the empty container.
    hosts.start((None, None));
    hosts.apply(0);
    hosts.apply(1);
    hosts.drop_origins();
    hosts.undo(&["achan", "ajob"]);
    let [claude, codex] = hosts.files().map(|file| fs::read_to_string(file).unwrap());
    assert_eq!(claude, "{\"mcpServers\":{}}");
    assert_eq!(
        toml::from_str::<Value>(&codex).unwrap(),
        json!({"mcp_servers": {}})
    );
    assert_eq!(hosts.entry_receipts().len(), 0);

    // The receipts of a first apply still tell what Suite made, so a
    // replacement by this version records it.
    hosts.start((None, None));
    hosts.apply(0);
    hosts.drop_origins();
    hosts.apply(1);
    hosts.undo(&["achan", "ajob"]);
    hosts.assert_start((None, None), "replacement of an older receipt");

    // The bytes that 0.1.46 recorded for an undo it could not finish.
    hosts.start((None, None));
    hosts.apply(0);
    hosts.drop_origins();
    let codex = &hosts.files()[1];
    let text = fs::read_to_string(codex).unwrap();
    fs::write(codex, text + "[features]\nweb = true").unwrap();
    hosts.undo(&["ajob", "achan"]);
    assert_eq!(
        fs::read_to_string(codex).unwrap(),
        "[features]\nweb = true\n"
    );
}

/// The receipt of `achan` stays when the file it was registered in is replaced,
/// also by one with another entry of that name, which its owner removes later.
#[test]
fn a_receipt_without_its_entry_does_not_tell_the_origin() {
    let foreign = [
        "\"achan\": {\"command\": \"other\"}",
        "achan = {command = \"other\"}\n",
    ];
    let later = [" ", "# later\n"];
    for foreign in [["", ""], foreign] {
        let hosts = Hosts::new();
        hosts.start((None, None));
        hosts.apply(0);
        hosts.undo(&["ajob"]);
        let claude = format!("{{ \"mcpServers\": {{{}}} }}\n", foreign[0]);
        let codex = format!("[mcp_servers] # keep\n{}", foreign[1]);
        hosts.start((Some(&claude), Some(&codex)));
        sync(&hosts.f, &["--tools", "ajob", "--apply"]);
        for (index, file) in hosts.files().iter().enumerate() {
            let mut text = fs::read_to_string(file).unwrap();
            if !foreign[index].is_empty() {
                let entry = [format!("{},", foreign[index]), foreign[index].to_owned()]
                    .into_iter()
                    .find(|entry| text.contains(entry))
                    .unwrap();
                text = text.replacen(&entry, "", 1);
            }
            fs::write(file, text + later[index]).unwrap();
        }
        hosts.undo(&["ajob"]);
        let [claude, codex] = hosts.contents().map(Option::unwrap);
        let value: Value = serde_json::from_str(&claude).unwrap();
        assert_eq!(value, json!({"mcpServers": {}}));
        assert_eq!(codex, "[mcp_servers] # keep\n# later\n");
    }
}

/// The older receipt of the second tool has the first one in its before image,
/// and the same file and container as the original.
#[test]
fn replacement_of_older_receipts_finds_the_oldest_before_image() {
    let hosts = Hosts::new();
    let tie = (Some("{\"mcpServers\": {}}"), Some("[mcp_servers]"));
    for start in STARTS.into_iter().chain([tie]) {
        for order in ORDERS {
            hosts.start(start);
            hosts.apply(0);
            hosts.drop_origins();
            hosts.apply(1);
            hosts.apply(2);
            hosts.undo(order);
            hosts.assert_start(start, &format!("{start:?} {order:?}"));
        }
    }
}

#[test]
fn undo_keeps_a_final_newline_that_suite_did_not_add() {
    let hosts = Hosts::new();
    // The entry goes inside the object, and above the first table.
    let start = (Some("{}"), Some("[features]\nweb = true"));
    for newline in ["\n", "\r\n"] {
        hosts.start(start);
        hosts.apply(0);
        for file in hosts.files() {
            let text = fs::read_to_string(&file).unwrap();
            fs::write(&file, text + newline).unwrap();
        }
        hosts.undo(&["achan", "ajob"]);
        assert_eq!(
            hosts.contents(),
            [start.0, start.1].map(|text| Some(text.unwrap().to_owned() + newline))
        );
    }
}

#[test]
fn a_copied_receipt_does_not_tell_the_origin() {
    let hosts = Hosts::new();
    hosts.start((None, None));
    hosts.apply(0);
    let receipts = hosts.f.store.home().join("receipts");
    let codex = hosts.files()[1].clone();
    let copy: Value = fs::read_dir(&receipts)
        .unwrap()
        .map(|entry| fs::read(entry.unwrap().path()).unwrap())
        .filter_map(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .find(|receipt| receipt["file"] == json!(codex) && receipt["name"] == "achan")
        .unwrap();
    assert_eq!(copy["origin"]["file"], false);
    let after: suite_hosts::receipt::Image = serde_json::from_value(copy["after"].clone()).unwrap();
    let installed = String::from_utf8(after.decode().unwrap().unwrap()).unwrap();
    let live = installed.strip_prefix("\"mcp_servers\".").unwrap();
    hosts.undo(&["achan,ajob"]);
    let backup = receipts.join("entry-backup.json");
    fs::write(&backup, serde_json::to_vec(&copy).unwrap()).unwrap();
    fs::set_permissions(&backup, fs::Permissions::from_mode(0o600)).unwrap();

    // Keep the exact entry live during the scan, then remove it independently.
    // Trusting the backup would make ajob's undo delete the pre-existing table.
    let start = "[mcp_servers]\n";
    fs::write(&codex, format!("{start}{live}")).unwrap();
    sync(
        &hosts.f,
        &["--hosts", "codex", "--tools", "ajob", "--apply"],
    );
    let text = fs::read_to_string(&codex).unwrap();
    assert!(text.contains(live));
    fs::write(&codex, text.replacen(live, "", 1)).unwrap();
    sync(&hosts.f, &["--hosts", "codex", "--tools", "ajob", "--undo"]);
    assert_eq!(fs::read_to_string(codex).unwrap(), start);
}

/// Orca moves the managed Codex profile to the personal file. The receipts of
/// earlier registrations keep the profile's path.
#[test]
fn a_receipt_from_before_a_redirect_tells_the_origin() {
    let hosts = Hosts::new();
    let orca = hosts.f.home.join("orca");
    let profile = orca.join("codex-accounts/test/home");
    let personal = hosts.files()[1].clone();
    let run = |tools: &str, action: &str, orca_home: &std::path::Path| {
        let output = hosts
            .f
            .command(env!("CARGO_BIN_EXE_asuite"))
            .env("CODEX_HOME", &profile)
            .env("ORCA_USER_DATA_PATH", orca_home)
            .args([
                "sync", "--hosts", "codex", "--tools", tools, action, "--json",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    let workspace = |id: &str| format!("[tools.{id}]\nworkspace = {}\n", json!(hosts.f.home));
    fs::write(
        hosts.f.store.home().join("config.toml"),
        workspace("achan") + &workspace("ajob"),
    )
    .unwrap();
    for order in [["achan", "ajob"], ["ajob", "achan"]] {
        fs::create_dir_all(&profile).unwrap();
        run("achan", "--apply", &hosts.f.home.join("unmanaged"));
        fs::create_dir_all(personal.parent().unwrap()).unwrap();
        fs::rename(profile.join("config.toml"), &personal).unwrap();
        run("ajob", "--apply", &orca);
        for tools in order {
            run(tools, "--undo", &orca);
        }
        assert!(!personal.exists(), "{order:?}");
    }

    // The personal file has its own content, and the profile's entry did not
    // move to it.
    fs::remove_dir_all(&profile).unwrap();
    fs::create_dir_all(&profile).unwrap();
    run("achan", "--apply", &hosts.f.home.join("unmanaged"));
    let start = "[mcp_servers] # keep\n";
    fs::write(&personal, start).unwrap();
    run("ajob", "--apply", &orca);
    let text = fs::read_to_string(&personal).unwrap();
    fs::write(&personal, text + "# later\n").unwrap();
    run("ajob", "--undo", &orca);
    assert_eq!(
        fs::read_to_string(&personal).unwrap(),
        format!("{start}# later\n")
    );
}
