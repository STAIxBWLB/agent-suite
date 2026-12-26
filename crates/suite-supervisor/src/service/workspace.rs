//! The `[tools.<id>]` tables of `<suite home>/config.toml`.

use super::config::{config_error, located, read_config, settings, toml_error};
use std::{
    fs,
    path::{Path, PathBuf},
};
use suite_catalog::Result;
use toml::de::{DeTable, DeValue};

/// The tools with a `[tools.<id>]` table.
pub(super) const WORKSPACE_TOOLS: [&str; 2] = ["achan", "ajob"];

/// Read `tools.<id>.workspace`.
pub fn load_workspace(suite_home: &Path, id: &str) -> Result<Option<String>> {
    let file = suite_home.join("config.toml");
    let text = read_config(&file)?;
    settings(&file, &text)?;
    let Some(workspace) = workspace_text(&file, &text, id)? else {
        return Ok(None);
    };
    // A moved or unmounted workspace must not disable unrelated services or
    // the other tool.
    let dir = Path::new(&workspace);
    if !dir.is_absolute() || !dir.is_dir() {
        return Err(config_error(
            &file,
            format!("tools.{id}.workspace must be an absolute path to an existing directory"),
        ));
    }
    // ajob enters and opens the directory before it answers a host.
    if id == "ajob"
        && let Err(error) = dir.join(".").metadata().and_then(|_| fs::read_dir(dir))
    {
        return Err(config_error(
            &file,
            format!("tools.ajob.workspace cannot be opened: {error}"),
        ));
    }
    // ajob refuses to start on a link, also one written as `link/` or `link/.`,
    // which the components leave out. A parent directory may be a link.
    if id == "ajob" && dir.components().collect::<PathBuf>().is_symlink() {
        return Err(config_error(
            &file,
            "tools.ajob.workspace is a symbolic link, which ajob refuses; name the directory it leads to",
        ));
    }
    Ok(Some(workspace))
}

/// Where `tools.<id>.workspace` can be added to a valid file without it.
pub(crate) enum Place {
    /// A `[tools.<id>]` table at the end of the file.
    Table,
    /// The table of the tool, which exists. TOML refuses a second one.
    Key,
    /// The inline `tools` table, which has no entry of the tool and cannot be
    /// extended from outside.
    Entry,
}

pub(crate) fn workspace_place(suite_home: &Path, id: &str) -> Place {
    let text = read_config(&suite_home.join("config.toml")).unwrap_or_default();
    if DeTable::parse(&format!("{text}\n[tools.{id}]\n")).is_ok() {
        return Place::Table;
    }
    let exists = DeTable::parse(&text).is_ok_and(|root| {
        let tools = root.get_ref().get("tools").map(|tools| tools.get_ref());
        matches!(tools, Some(DeValue::Table(tables)) if tables.contains_key(id))
    });
    if exists { Place::Key } else { Place::Entry }
}

/// Read the setting of one tool. Only the table of that tool must be valid. The
/// parsed document has the position and the key of each value, and unlike a
/// derived struct it never reads an array as a table.
pub(super) fn workspace_text(file: &Path, text: &str, id: &str) -> Result<Option<String>> {
    let error = |offset, cause: &str| Err(config_error(file, located(text, offset, cause)));
    let root = DeTable::parse(text).map_err(|e| config_error(file, toml_error(text, &e)))?;
    let Some(tools) = root.get_ref().get("tools") else {
        return Ok(None);
    };
    let DeValue::Table(tables) = tools.get_ref() else {
        return error(tools.span().start, "tools must be a table");
    };
    for key in tables.keys() {
        if !WORKSPACE_TOOLS.contains(&&**key.get_ref()) {
            let cause = format!(
                "unknown field `{}`, expected `achan` or `ajob` in tools",
                key.get_ref()
            );
            return error(key.span().start, &cause);
        }
    }
    let Some(tool) = tables.get(id) else {
        return Ok(None);
    };
    let DeValue::Table(settings) = tool.get_ref() else {
        return error(tool.span().start, &format!("tools.{id} must be a table"));
    };
    for key in settings.keys() {
        if key.get_ref() != "workspace" {
            let cause = format!(
                "unknown field `{}`, expected `workspace` in tools.{id}",
                key.get_ref()
            );
            return error(key.span().start, &cause);
        }
    }
    match settings.get("workspace").map(|v| (v.span(), v.get_ref())) {
        None => Ok(None),
        Some((_, DeValue::String(dir))) => Ok(Some(dir.to_string())),
        Some((span, _)) => {
            let cause = format!("tools.{id}.workspace must be a string");
            error(span.start, &cause)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::config::{
        load_config,
        tests::{catalog, parse},
    };

    #[test]
    fn tool_workspaces_coexist_with_services() {
        let home = tempfile::tempdir().unwrap();
        let file = home.path().join("config.toml");
        let workspace = home.path().to_str().unwrap();
        let services = "version = 1\n[[services]]\nname = \"console\"\ntool = \"acon\"\n";
        fs::write(&file, services).unwrap();
        let original = load_config(home.path(), &catalog()).unwrap();
        let table = |id| format!("[tools.{id}]\nworkspace = {workspace:?}\n");
        for (set, tables) in [
            (&[][..], String::new()),
            (&["achan"], table("achan")),
            (&["ajob"], table("ajob")),
            (&["achan", "ajob"], table("achan") + &table("ajob")),
        ] {
            for (services, expected) in [(services, &original[..]), ("", &[])] {
                let combined = format!("{services}{tables}");
                fs::write(&file, &combined).unwrap();
                for id in ["achan", "ajob"] {
                    let loaded = load_workspace(home.path(), id).unwrap();
                    let expected = set.contains(&id).then_some(workspace);
                    assert_eq!(loaded.as_deref(), expected, "{id}: {combined}");
                }
                let updated = load_config(home.path(), &catalog()).unwrap();
                assert_eq!(serde_json::json!(updated), serde_json::json!(expected));
                assert_eq!(fs::read_to_string(&file).unwrap(), combined);
            }
        }
        // A lost workspace is an error of its own tool only.
        fs::write(
            &file,
            format!(
                "{}[tools.ajob]\nworkspace = \"/missing/dir\"\n",
                table("achan")
            ),
        )
        .unwrap();
        assert!(load_workspace(home.path(), "achan").unwrap().is_some());
        let error = load_workspace(home.path(), "ajob").unwrap_err().to_string();
        assert!(error.contains("tools.ajob.workspace must be"), "{error}");
        // So is anything else that is wrong in its table, in either direction.
        for (valid, invalid) in [("achan", "ajob"), ("ajob", "achan")] {
            for (value, cause) in [
                (
                    "{ workspace = 1 }".into(),
                    format!(
                        "line 2, column {}: tools.{invalid}.workspace must be a string",
                        invalid.len() + 18
                    ),
                ),
                (
                    "{ workdir = 1 }".into(),
                    format!("unknown field `workdir`, expected `workspace` in tools.{invalid}"),
                ),
                // An array must not pass as a table with its first element.
                (
                    format!("[{workspace:?}, {workspace:?}]"),
                    format!(
                        "line 2, column {}: tools.{invalid} must be a table",
                        invalid.len() + 4
                    ),
                ),
            ] {
                let text = format!("[tools]\n{invalid} = {value}\n{}", table(valid));
                fs::write(&file, &text).unwrap();
                let loaded = load_workspace(home.path(), valid).unwrap();
                assert_eq!(loaded.as_deref(), Some(workspace), "{text}");
                for error in [
                    load_workspace(home.path(), invalid).unwrap_err(),
                    load_config(home.path(), &catalog()).unwrap_err(),
                ] {
                    assert!(error.to_string().contains(&cause), "{text}: {error}");
                }
            }
        }
        // Two tables without an ID must not set the tools in declaration order.
        let text =
            format!("tools = [{{ workspace = {workspace:?} }}, {{ workspace = {workspace:?} }}]");
        fs::write(&file, text).unwrap();
        for id in ["achan", "ajob"] {
            let error = load_workspace(home.path(), id).unwrap_err().to_string();
            assert!(
                error.contains("line 1, column 9: tools must be a table"),
                "{error}"
            );
        }
        let text = format!("[[tools]]\nworkspace = {workspace:?}\n").repeat(2);
        fs::write(&file, text).unwrap();
        for id in ["achan", "ajob"] {
            let error = load_workspace(home.path(), id).unwrap_err().to_string();
            assert!(
                error.contains("line 1, column 1: tools must be a table"),
                "{error}"
            );
        }
        let text = format!("[[tools.ajob]]\nworkspace = {workspace:?}\n");
        fs::write(&file, text).unwrap();
        let error = load_workspace(home.path(), "ajob").unwrap_err().to_string();
        assert!(
            error.contains("line 1, column 1: tools.ajob must be a table"),
            "{error}"
        );
        for invalid in [
            "[tools.achan]\nworkspace = 1",
            "[tools.achan]\nworkdir = 1",
            "[tools.ajob]\nworkspace = 1",
            "[tools.ajob]\nworkdir = 1",
            "[tools.other]",
        ] {
            assert!(parse(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn ajob_workspace_must_not_be_a_link() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path();
        fs::create_dir_all(root.join("real/jobs")).unwrap();
        std::os::unix::fs::symlink(root.join("real/jobs"), root.join("link")).unwrap();
        std::os::unix::fs::symlink(root.join("real"), root.join("parent")).unwrap();
        for (path, linked) in [
            ("link", true),
            ("link/", true),
            ("link/.", true),
            ("real/jobs/", false),
            ("parent/jobs", false),
        ] {
            let dir = format!("{}/{path}", root.to_str().unwrap());
            for id in ["achan", "ajob"] {
                let text = format!("[tools.{id}]\nworkspace = {dir:?}\n");
                fs::write(root.join("config.toml"), text).unwrap();
                match load_workspace(root, id) {
                    Ok(loaded) => {
                        assert!(!linked || id == "achan", "{id}: {path}");
                        assert_eq!(loaded.as_deref(), Some(&*dir));
                    }
                    Err(error) => {
                        assert!(linked && id == "ajob", "{id}: {path}: {error}");
                        let error = error.to_string();
                        assert!(
                            error.contains("config.toml: tools.ajob.workspace is a symbolic link"),
                            "{error}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn ajob_workspace_must_be_accessible() {
        use std::os::unix::fs::PermissionsExt;
        // Root passes every permission check.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("jobs");
        fs::create_dir(&dir).unwrap();
        for (mode, usable) in [(0o700, true), (0o600, false), (0o300, false)] {
            fs::set_permissions(&dir, fs::Permissions::from_mode(mode)).unwrap();
            for id in ["achan", "ajob"] {
                let text = format!("[tools.{id}]\nworkspace = {dir:?}\n");
                fs::write(home.path().join("config.toml"), text).unwrap();
                match load_workspace(home.path(), id) {
                    Ok(_) => assert!(usable || id == "achan", "{id}: {mode:o}"),
                    Err(error) => {
                        assert!(!usable && id == "ajob", "{id}: {mode:o}: {error}");
                        let error = error.to_string();
                        assert!(
                            error.contains("tools.ajob.workspace cannot be opened"),
                            "{error}"
                        );
                    }
                }
            }
        }
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
}
