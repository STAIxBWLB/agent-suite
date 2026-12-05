use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
};
use suite_hosts::{
    Refusal,
    entry::{Change, apply_entry, plan_entry, undo_entry},
    hosts::Scope,
    paths::{Environment, HostEnvironment, HostPaths, ResolveOptions, resolve_host_paths},
    receipt::{Image, Receipt, Target, digest, read_receipt, receipt_path, write_receipt},
};

const FIXTURES: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../vendor/agent-hosts/fixtures"
);

fn read(file: &str) -> Value {
    serde_json::from_slice(&fs::read(Path::new(FIXTURES).join(file)).unwrap()).unwrap()
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}

fn mode(value: &Value) -> u32 {
    value.as_u64().unwrap() as u32
}

fn write(path: &Path, content: impl AsRef<[u8]>, mode: u32) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn change(change: Change) -> Value {
    serde_json::to_value(change).unwrap()
}

#[test]
fn tagged_package_cases_replay_exact_bytes_and_modes() {
    for family in [
        "v1/copilot.json",
        "v1/kiro.json",
        "v1/suite-managed.json",
        "v1/suite-managed-undo.json",
    ] {
        let fixtures = read(family);
        for vector in fixtures["receiptNames"].as_array().into_iter().flatten() {
            let target = Target {
                host: "copilot".into(),
                file: PathBuf::from(text(&vector["file"])),
                name: text(&vector["name"]).into(),
            };
            let actual = receipt_path(Path::new("/receipts"), &target).unwrap();
            assert_eq!(actual.file_name().unwrap(), text(&vector["basename"]));
        }
        for case in fixtures["cases"].as_array().unwrap() {
            let id = text(&case["id"]);
            let temp = tempfile::tempdir().unwrap();
            let home = temp.path().canonicalize().unwrap();
            let expand = |value: &str| value.replace("$FIXTURE", home.to_str().unwrap());
            let path = |value: &str| PathBuf::from(expand(value));
            let host = text(&case["host"]);
            let name = text(&case["name"]);
            let owner = case["owner"].as_str();
            let variables = case["env"]
                .as_object()
                .unwrap()
                .iter()
                .map(|(key, val)| (key.clone(), expand(text(val))))
                .collect();
            for (link, destination) in case["directoryLinks"].as_object().into_iter().flatten() {
                let link = path(link);
                let destination = path(text(destination));
                fs::create_dir_all(&destination).unwrap();
                fs::create_dir_all(link.parent().unwrap()).unwrap();
                symlink(destination, link).unwrap();
            }
            let options = ResolveOptions {
                hosts: &[host],
                ..ResolveOptions::default()
            };
            let paths = resolve_host_paths(
                &HostEnvironment {
                    home: &home,
                    variables: &variables,
                },
                &options,
            )
            .unwrap();
            let file = path(text(&case["file"]));
            let target = Target {
                host: host.into(),
                file: file.clone(),
                name: name.into(),
            };
            let directory = case["suiteReceipt"].as_str().map_or_else(
                || home.join("tool-receipts"),
                |_| paths.suite_receipts.clone().unwrap(),
            );
            for (filename, image) in case["before"].as_object().unwrap() {
                let file = path(filename);
                let linked = case["links"][filename].as_str().map(path);
                write(
                    linked.as_deref().unwrap_or(&file),
                    expand(text(&image["text"])),
                    mode(&image["mode"]),
                );
                if let Some(linked) = linked {
                    fs::create_dir_all(file.parent().unwrap()).unwrap();
                    symlink(linked, file).unwrap();
                }
            }
            let receipt_file = receipt_path(&directory, &target).unwrap();
            if let Some(seed) = case["suiteReceipt"].as_str() {
                let mut receipt: Receipt = serde_json::from_value(read(seed)).unwrap();
                receipt.target.file = file.clone();
                write(&receipt_file, serde_json::to_vec(&receipt).unwrap(), 0o600);
            }
            let expanded_entry = serde_json::from_str(&expand(&case["entry"].to_string())).unwrap();
            let plan = plan_entry(&paths, host, name, Some(expanded_entry), owner);
            let expected = &case["plan"];
            let assert_snapshot = |snapshot: &Value| {
                for (filename, image) in snapshot.as_object().unwrap() {
                    let filename = path(filename);
                    assert_eq!(
                        fs::read_to_string(&filename).unwrap(),
                        expand(text(&image["text"])),
                        "{id}"
                    );
                    assert_eq!(
                        fs::metadata(filename).unwrap().permissions().mode() & 0o777,
                        mode(&image["mode"]),
                        "{id}"
                    );
                }
            };
            if expected["change"] == "refused" {
                let issue = plan.err().unwrap();
                let refusal = issue.downcast_ref::<Refusal>().unwrap();
                assert_eq!(refusal.code, text(&expected["code"]), "{id}: {issue}");
                assert_snapshot(&case["before"]);
                continue;
            }
            let plan = plan.unwrap_or_else(|err| panic!("{id}: {err}"));
            assert_eq!(change(plan.change), expected["change"], "{id}");
            let applied = apply_entry(&plan, &directory, &variables)
                .unwrap_or_else(|err| panic!("{id}: {err}"));
            assert_eq!(change(applied.change), expected["change"], "{id}");
            assert_snapshot(&case["afterApply"]);
            if receipt_file.exists() {
                assert_eq!(
                    read_receipt(&receipt_file, &target)
                        .unwrap()
                        .1
                        .unwrap()
                        .owner
                        .as_deref(),
                    owner,
                    "{id}"
                );
            }
            if let Some(seed) = case["suiteReceiptAfterApply"].as_str() {
                let suite_file =
                    receipt_path(paths.suite_receipts.as_deref().unwrap(), &target).unwrap();
                let mut suite: Receipt = serde_json::from_value(read(seed)).unwrap();
                suite.target.file = file.clone();
                let suite_bytes = serde_json::to_vec(&suite).unwrap();
                let caller_bytes = fs::read(&receipt_file).unwrap();
                write(&suite_file, &suite_bytes, 0o600);
                let assert_unchanged = || {
                    assert_snapshot(&case["afterApply"]);
                    assert_eq!(fs::read(&receipt_file).unwrap(), caller_bytes);
                };
                let assert_refusal = |paths: &HostPaths, code| {
                    let error = undo_entry(paths, host, name, &directory, owner)
                        .err()
                        .unwrap();
                    assert_eq!(
                        error.downcast_ref::<Refusal>().unwrap().code,
                        code,
                        "{id}: {error}"
                    );
                    assert_unchanged();
                    assert_no_config_lock(&file);
                };
                assert_refusal(&paths, "suite-managed");
                assert_eq!(fs::read(&suite_file).unwrap(), suite_bytes);

                let empty = home.join("no-caller-receipts");
                let outcome = undo_entry(&paths, host, name, &empty, None).unwrap();
                assert_eq!(outcome.change, Change::Unchanged);
                assert_eq!(outcome.code, Some("no-receipt"));
                assert!(!empty.exists());
                assert_unchanged();
                assert_eq!(fs::read(&suite_file).unwrap(), suite_bytes);

                for variable in ["AGENT_SUITE_HOME", "AGENTHUB_HOME"] {
                    let mut relative = variables.clone();
                    relative.insert(variable.into(), "relative".into());
                    let paths = resolve_host_paths(
                        &HostEnvironment {
                            home: &home,
                            variables: &relative,
                        },
                        &options,
                    )
                    .unwrap();
                    assert_refusal(&paths, "relative-override");
                    assert_eq!(fs::read(&suite_file).unwrap(), suite_bytes);
                }

                let malformed = b"not a suite receipt";
                write(&suite_file, malformed, 0o600);
                assert_refusal(&paths, "invalid-receipt");
                assert_eq!(fs::read(&suite_file).unwrap(), malformed);
                fs::remove_file(&suite_file).unwrap();

                let linked = home.join("linked-suite-receipt.json");
                write(&linked, &suite_bytes, 0o600);
                symlink(&linked, &suite_file).unwrap();
                assert_refusal(&paths, "invalid-receipt");
                assert_eq!(fs::read_link(&suite_file).unwrap(), linked);
                assert_eq!(fs::read(&linked).unwrap(), suite_bytes);

                // Upstream undoes as asuite. Rust preserves the caller-receipt owner
                // match, so remove suite ownership and undo as the original caller.
                fs::remove_file(&suite_file).unwrap();
            }
            undo_entry(&paths, host, name, &directory, owner)
                .unwrap_or_else(|err| panic!("{id}: {err}"));
            assert_snapshot(&case["afterUndo"]);
            assert!(!receipt_file.exists(), "{id}");
        }
    }
}

fn assert_no_config_lock(config: &Path) {
    let mut sentinel = config.as_os_str().to_owned();
    sentinel.push(".agent-hosts.lock");
    assert_eq!(
        fs::symlink_metadata(sentinel).unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
}

#[test]
fn undo_rejects_invalid_owner_before_receipt_lookup() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    let variables = Environment::new();
    let paths = resolve_host_paths(
        &HostEnvironment {
            home: &home,
            variables: &variables,
        },
        &ResolveOptions::default(),
    )
    .unwrap();
    let directory = home.join("caller-receipts");
    let config = &paths.paths["copilot"][0];
    write(config, "{}", 0o600);
    let oversized = "a".repeat(257);
    for receipt_exists in [false, true] {
        if receipt_exists {
            let plan = plan_entry(
                &paths,
                "copilot",
                "managed",
                Some(serde_json::json!({"command": "fixture"})),
                Some("caller"),
            )
            .unwrap();
            apply_entry(&plan, &directory, &variables).unwrap();
        }
        let target = Target {
            host: "copilot".into(),
            file: config.clone(),
            name: "managed".into(),
        };
        let receipt = receipt_path(&directory, &target).unwrap();
        let before_config = fs::read(config).unwrap();
        let before_receipt = fs::read(&receipt).ok();
        assert_eq!(before_receipt.is_some(), receipt_exists);
        for owner in [
            "",
            "bad
owner",
            oversized.as_str(),
        ] {
            let error = undo_entry(&paths, "copilot", "managed", &directory, Some(owner))
                .err()
                .unwrap();
            assert_eq!(
                error.downcast_ref::<Refusal>().unwrap().code,
                "invalid-entry"
            );
            assert_eq!(fs::read(config).unwrap(), before_config);
            assert_eq!(fs::read(&receipt).ok(), before_receipt);
            assert_eq!(directory.exists(), receipt_exists);
            assert_no_config_lock(config);
        }
    }
}

#[test]
fn package_receipts_round_trip_and_undo() {
    for filename in [
        "receipts/package/owner-absent.json",
        "receipts/package/owner-present.json",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let paths = resolve_host_paths(
            &HostEnvironment {
                home: &home,
                variables: &Environment::new(),
            },
            &ResolveOptions::default(),
        )
        .unwrap();
        let upstream = fs::read_to_string(Path::new(FIXTURES).join(filename))
            .unwrap()
            .replace("$FIXTURE", home.to_str().unwrap());
        let target = Target {
            host: "copilot".into(),
            file: paths.paths["copilot"][0].clone(),
            name: "managed".into(),
        };
        let dir = paths.suite_receipts.as_deref().unwrap();
        let path = receipt_path(dir, &target).unwrap();
        write(&path, &upstream, 0o600);
        let (image, loaded) = read_receipt(&path, &target).unwrap();
        let receipt = loaded.unwrap();
        write_receipt(&path, &image, Some(&receipt)).unwrap();
        // Upstream writeReceipt uses JSON.stringify, retaining fixture member order.
        let compact =
            serde_json::to_vec(&serde_json::from_str::<Value>(&upstream).unwrap()).unwrap();
        assert_eq!(fs::read(&path).unwrap(), compact);
        write(
            &receipt.target.file,
            receipt.after.decode().unwrap().unwrap(),
            receipt.after.mode,
        );
        let result = undo_entry(
            &paths,
            "copilot",
            &receipt.target.name,
            dir,
            receipt.owner.as_deref(),
        )
        .unwrap();
        assert_eq!(result.change, Change::Removed);
        assert_eq!(
            fs::read(&receipt.target.file).unwrap(),
            receipt.before.decode().unwrap().unwrap()
        );
    }
}

#[test]
fn tagged_legacy_receipts_restore_only_the_mcp_entry() {
    for filename in [
        "receipts/agent-mem/v1.json",
        "receipts/agent-mem/v2.json",
        "receipts/agent-mem/agy-v1.json",
        "receipts/agent-research/v1.json",
        "receipts/agent-research/agy-v1.json",
        "receipts/vault-mem/v1.json",
        "receipts/vault-mem/agy-v1.json",
    ] {
        let mut fixture = read(filename);
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let expand = |value: &str| value.replace("$FIXTURE", home.to_str().unwrap());
        let path = |value: &str| PathBuf::from(expand(value));
        let host = text(&fixture["host"]).to_owned();
        let name = text(&fixture["name"]).to_owned();
        let file = path(text(&fixture["file"]));
        let dir = path(text(&fixture["receiptDir"]));
        let workspace = fixture["workspaceRoot"].as_str().map(path);
        let receipt_file = if name == "amem" {
            match &workspace {
                Some(workspace) => dir.join(format!("agy-{}.json", digest(workspace).unwrap())),
                None => dir.join(format!("{host}.json")),
            }
        } else {
            let hash = format!("{:x}", Sha256::digest(file.to_str().unwrap()));
            dir.join(format!("{host}-{}.json", &hash[..16]))
        };
        if let Some(changes) = fixture["receipt"]["changes"].as_array_mut() {
            for change in changes {
                for label in ["before", "after", "start"] {
                    if let Some(value) = change.get_mut(label) {
                        let image: Image = serde_json::from_value(value.clone()).unwrap();
                        if let Some(bytes) = image.decode().unwrap() {
                            *value = serde_json::to_value(Image::new(
                                expand(&String::from_utf8(bytes).unwrap()),
                                image.mode,
                            ))
                            .unwrap();
                        }
                    }
                }
            }
        }
        let contents = expand(&fixture["receipt"].to_string());
        write(&receipt_file, &contents, 0o600);
        write(
            &file,
            expand(text(&fixture["after"])),
            mode(&fixture["mode"]),
        );
        let mut hook = None;
        if let Some(change) = fixture["receipt"]["changes"]
            .as_array()
            .and_then(|changes| changes.get(1))
        {
            let image: Image = serde_json::from_value(change["after"].clone()).unwrap();
            let file = path(text(&change["path"]));
            let data = image.decode().unwrap().unwrap();
            write(&file, &data, image.mode);
            hook = Some((file, data));
        }
        let paths = resolve_host_paths(
            &HostEnvironment {
                home: &home,
                variables: &Environment::new(),
            },
            &ResolveOptions {
                workspace: workspace.as_deref(),
                hosts: &[&host],
                scopes: if workspace.is_some() {
                    &[Scope::Project]
                } else {
                    &[Scope::User]
                },
                ..ResolveOptions::default()
            },
        )
        .unwrap();
        let result = undo_entry(&paths, &host, &name, &dir, None)
            .unwrap_or_else(|error| panic!("{filename}: {error}"));
        assert_eq!(result.change, Change::Restored, "{filename}");
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            expand(text(&fixture["before"])),
            "{filename}"
        );
        assert_eq!(fs::read_to_string(receipt_file).unwrap(), contents);
        if let Some((file, data)) = hook {
            assert_eq!(fs::read(file).unwrap(), data);
        }
    }
}

#[test]
fn tagged_consumer_copies_replay_with_recorded_package_divergences() {
    for family in [
        "copies/agent-mem.json",
        "copies/agent-research.json",
        "copies/vault-mem.json",
    ] {
        for case in read(family)["cases"].as_array().unwrap() {
            let id = text(&case["id"]);
            let temp = tempfile::tempdir().unwrap();
            let home = temp.path().canonicalize().unwrap();
            let expand = |value: &str| value.replace("$FIXTURE", home.to_str().unwrap());
            let host = text(&case["host"]);
            let name = text(&case["name"]);
            let file = PathBuf::from(expand(text(&case["file"])));
            let directory = home.join("receipts");
            for (filename, image) in case["before"].as_object().unwrap() {
                if !image.is_null() {
                    write(
                        Path::new(&expand(filename)),
                        expand(text(&image["text"])),
                        mode(&image["mode"]),
                    );
                }
            }
            let variables = case["env"]
                .as_object()
                .unwrap()
                .iter()
                .map(|(key, value)| (key.clone(), expand(text(value))))
                .collect();
            let workspace = home.join("workspace");
            let paths = resolve_host_paths(
                &HostEnvironment {
                    home: &home,
                    variables: &variables,
                },
                &ResolveOptions {
                    hosts: &[host],
                    workspace: Some(&workspace),
                    scopes: if host == "agy" {
                        &[Scope::Project]
                    } else {
                        &[Scope::User]
                    },
                    ..ResolveOptions::default()
                },
            )
            .unwrap();
            let entry = serde_json::from_str(&expand(&case["entry"].to_string())).unwrap();
            let plan = plan_entry(&paths, host, name, Some(entry), None);
            if id == "jcode-empty-home" {
                assert_eq!(
                    plan.err().unwrap().downcast::<Refusal>().unwrap().code,
                    "empty-override"
                );
                assert!(!file.exists());
                continue;
            }
            let plan = plan.unwrap_or_else(|error| panic!("{family}/{id}: {error}"));
            let expected = if id == "qwen-tilde-home" {
                Value::from("add")
            } else {
                case["plan"]["change"].clone()
            };
            assert_eq!(change(plan.change), expected, "{family}/{id}");
            apply_entry(&plan, &directory, &variables)
                .unwrap_or_else(|error| panic!("{family}/{id}: {error}"));
            let applied = fs::read_to_string(&file).unwrap();
            if let Some(captured) = case["afterApply"][text(&case["file"])]["text"].as_str() {
                let captured = expand(captured);
                if host == "codex" {
                    let parse = |text: &str| text.parse::<toml::Table>().unwrap();
                    assert_eq!(
                        parse(&applied)["mcp_servers"],
                        parse(&captured)["mcp_servers"],
                        "{family}/{id}"
                    );
                } else {
                    let parse = |text: &str| serde_json::from_str::<Value>(text).unwrap();
                    let key = match host {
                        "opencode" => "mcp",
                        "jcode" => "servers",
                        _ => "mcpServers",
                    };
                    let mut expected = parse(&captured);
                    if id == "qwen-tilde-home" {
                        expected[key][name] =
                            serde_json::from_str(&expand(&case["entry"].to_string())).unwrap();
                    }
                    assert_eq!(parse(&applied)[key], expected[key], "{family}/{id}");
                }
            }
            undo_entry(&paths, host, name, &directory, None).unwrap();
            for (filename, image) in case["before"].as_object().unwrap() {
                let filename = PathBuf::from(expand(filename));
                if image.is_null() {
                    assert!(!filename.exists());
                } else {
                    assert_eq!(
                        fs::read_to_string(&filename).unwrap(),
                        expand(text(&image["text"])),
                        "{family}/{id}"
                    );
                    assert_eq!(
                        fs::metadata(&filename).unwrap().permissions().mode() & 0o777,
                        mode(&image["mode"])
                    );
                }
            }
        }
    }
}
