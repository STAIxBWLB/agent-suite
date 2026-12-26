//! Read-only Suite settings and declared services in `<suite home>/config.toml`.

use serde::{
    Deserialize, Serialize,
    de::{DeserializeOwned, IgnoredAny},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    net::SocketAddr,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};
use suite_catalog::{Result, catalog::Catalog};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig<T> {
    version: Option<u32>,
    #[serde(default)]
    services: Vec<RawService>,
    tools: Option<T>,
}

/// The type of each tool table is a parameter, so that reading one tool's
/// setting can ignore what the other table contains.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Tools<A, J> {
    achan: Option<A>,
    ajob: Option<J>,
}

/// A map, because a derived struct also accepts an array and drops its rest.
type Tool = BTreeMap<Setting, toml::Value>;

#[derive(Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(field_identifier, rename_all = "lowercase")]
enum Setting {
    Workspace,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawService {
    name: String,
    tool: String,
    #[serde(default)]
    args: Vec<String>,
    address: Option<String>,
}

/// A declared service, resolved to the stable launcher it runs.
#[derive(Clone, Debug, Serialize)]
pub struct Service {
    pub name: String,
    pub tool: String,
    pub program: PathBuf,
    pub args: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
}

pub(super) fn config_error(
    file: &Path,
    detail: impl std::fmt::Display,
) -> Box<dyn std::error::Error + Send + Sync> {
    format!("{}: {detail}; correct the file and retry", file.display()).into()
}

/// The location, key and cause of a TOML error. Its own text also quotes the
/// source line, and a type error quotes the value, either of which can be private.
fn toml_error(text: &str, error: &toml::de::Error) -> String {
    let message = error.message();
    let cause = match message.rsplit_once(", expected ") {
        Some((found, expected)) if found.starts_with("invalid ") && found.contains(": ") => {
            let kind = found.split(": ").next().unwrap_or(found);
            format!("{kind}, expected {expected}")
        }
        _ => message.to_owned(),
    };
    let Some(before) = error.span().and_then(|span| text.get(..span.start)) else {
        return format!("TOML parse error: {cause}");
    };
    let line = before.matches('\n').count() + 1;
    let column = before.chars().rev().take_while(|c| *c != '\n').count() + 1;
    format!("TOML parse error at line {line}, column {column}: {cause}")
}

pub(super) fn valid_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 32
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
}

/// Read `<suite home>/config.toml`. A missing file declares no services.
pub fn load_config(suite_home: &Path, catalog: &Catalog) -> Result<Vec<Service>> {
    let file = suite_home.join("config.toml");
    parse_config(&file, &read_config(&file)?, suite_home, catalog)
}

/// Read `tools.<id>.workspace`.
pub fn load_workspace(suite_home: &Path, id: &str) -> Result<Option<String>> {
    let file = suite_home.join("config.toml");
    let text = read_config(&file)?;
    let tool = match id {
        "achan" => settings::<Tools<Tool, IgnoredAny>>(&file, &text)?
            .1
            .and_then(|tools| tools.achan),
        "ajob" => settings::<Tools<IgnoredAny, Tool>>(&file, &text)?
            .1
            .and_then(|tools| tools.ajob),
        _ => None,
    };
    let Some(workspace) = workspace_text(&file, id, tool)? else {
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

fn workspace_text(file: &Path, id: &str, tool: Option<Tool>) -> Result<Option<String>> {
    match tool.and_then(|mut tool| tool.remove(&Setting::Workspace)) {
        None => Ok(None),
        Some(toml::Value::String(dir)) => Ok(Some(dir)),
        Some(_) => Err(config_error(
            file,
            format!("tools.{id}.workspace must be a string"),
        )),
    }
}

fn read_config(file: &Path) -> Result<String> {
    // A non-blocking open, then a file-type check on the descriptor, so a
    // FIFO at the path cannot stall the read.
    let opened = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(file);
    let mut handle = match opened {
        Ok(handle) => handle,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(String::new()),
        Err(error) => return Err(config_error(file, error)),
    };
    (|| -> io::Result<String> {
        if !handle.metadata()?.file_type().is_file() {
            return Err(io::Error::other("is not a regular file"));
        }
        let mut text = String::new();
        io::Read::read_to_string(&mut handle, &mut text)?;
        Ok(text)
    })()
    .map_err(|error| config_error(file, error))
}

fn settings<T: DeserializeOwned>(file: &Path, text: &str) -> Result<(Vec<RawService>, Option<T>)> {
    let raw: RawConfig<T> =
        toml::from_str(text).map_err(|error| config_error(file, toml_error(text, &error)))?;
    match raw.version {
        Some(1) => {}
        None if raw.services.is_empty() => {}
        None => return Err(config_error(file, "missing version = 1 for services")),
        Some(version) => {
            return Err(config_error(
                file,
                format!("unsupported version {version}; use version = 1"),
            ));
        }
    }
    Ok((raw.services, raw.tools))
}

pub(super) fn parse_config(
    file: &Path,
    text: &str,
    suite_home: &Path,
    catalog: &Catalog,
) -> Result<Vec<Service>> {
    let (declared, tools) = settings::<Tools<Tool, Tool>>(file, text)?;
    if let Some(tools) = tools {
        workspace_text(file, "achan", tools.achan)?;
        workspace_text(file, "ajob", tools.ajob)?;
    }
    let mut names = BTreeSet::new();
    let mut addresses = BTreeSet::new();
    let mut services = Vec::new();
    for service in declared {
        let key = format!("services.{}", service.name);
        if !valid_name(&service.name) {
            return Err(config_error(
                file,
                format!(
                    "service name {:?} must match [a-z0-9][a-z0-9-]{{0,31}}",
                    service.name
                ),
            ));
        }
        if !names.insert(service.name.clone()) {
            return Err(config_error(file, format!("{key} is declared twice")));
        }
        let Some(tool) = catalog.get(&service.tool) else {
            return Err(config_error(
                file,
                format!("{key}.tool {} is not a catalog tool", service.tool),
            ));
        };
        // The runner itself would start another runner that rereads these
        // declarations, without bound.
        if service.tool == "asuite" {
            return Err(config_error(
                file,
                format!(
                    "{key}.tool asuite would run the service runner recursively; name another tool"
                ),
            ));
        }
        if !tool.binaries.contains(&service.tool) {
            return Err(config_error(
                file,
                format!(
                    "{key}.tool {} exports no launcher of that name; name a tool whose launcher matches its id",
                    service.tool
                ),
            ));
        }
        if let Some(address) = &service.address {
            if address.contains('%') {
                return Err(config_error(
                    file,
                    format!("{key}.address {address} must not carry an IPv6 scope"),
                ));
            }
            let parsed: SocketAddr = address.parse().map_err(|_| {
                config_error(
                    file,
                    format!("{key}.address {address} is not an IP:port literal"),
                )
            })?;
            if !parsed.ip().is_loopback()
                || parsed.port() == 0
                || matches!(parsed, SocketAddr::V6(v6) if v6.scope_id() != 0)
            {
                return Err(config_error(
                    file,
                    format!(
                        "{key}.address {address} must be an unscoped loopback address with a non-zero port"
                    ),
                ));
            }
            if !addresses.insert(parsed) {
                return Err(config_error(
                    file,
                    format!("{key}.address {address} is already declared"),
                ));
            }
        }
        let placeholders = ["{address}", "{host}", "{port}"];
        if service.args.iter().any(|arg| arg.contains('\0')) {
            return Err(config_error(
                file,
                format!(
                    "{key}.args contains a NUL character, which a program argument cannot carry"
                ),
            ));
        }
        let uses_address = service
            .args
            .iter()
            .any(|arg| placeholders.iter().any(|name| arg.contains(name)));
        if uses_address && service.address.is_none() {
            return Err(config_error(
                file,
                format!(
                    "{key}.args uses {{address}}, {{host}} or {{port}} but {key}.address is not set"
                ),
            ));
        }
        let parsed = service
            .address
            .as_deref()
            .and_then(|address| address.parse::<SocketAddr>().ok());
        let args = service
            .args
            .iter()
            .map(|arg| match (&service.address, parsed) {
                (Some(address), Some(parsed)) => arg
                    .replace("{address}", address)
                    .replace("{host}", &parsed.ip().to_string())
                    .replace("{port}", &parsed.port().to_string()),
                _ => arg.clone(),
            })
            .collect();
        services.push(Service {
            program: suite_home.join("bin").join(&service.tool),
            name: service.name,
            tool: service.tool,
            args,
            address: service.address,
        });
    }
    Ok(services)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog() -> Catalog {
        Catalog::parse(
            r#"version = 1
[[tools]]
id = "acon"
kind = "release"
source = "example/acon"
binaries = ["acon"]
[[tools]]
id = "asuite"
kind = "release"
source = "example/asuite"
binaries = ["asuite"]
"#,
        )
        .unwrap()
    }

    fn parse(text: &str) -> Result<Vec<Service>> {
        parse_config(
            Path::new("/s/config.toml"),
            text,
            Path::new("/s"),
            &catalog(),
        )
    }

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
                    format!("tools.{invalid}.workspace must be a string"),
                ),
                (
                    "{ workdir = 1 }".into(),
                    "unknown field `workdir`, expected `workspace`".into(),
                ),
                // An array must not pass as a table with its first element.
                (
                    format!("[{workspace:?}, {workspace:?}]"),
                    "invalid type, expected a map".into(),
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
    fn toml_errors_name_the_place_and_not_the_value() {
        for (text, expected) in [
            (
                "version = 1\n[tools.ajob]\nworkdir = \"private\"",
                "at line 3, column 1: unknown field `workdir`, expected `workspace`",
            ),
            (
                "version = \"private, expected private\"",
                "at line 1, column 11: invalid type, expected u32",
            ),
            ("[tools.ajob]\nworkspace = \"private", "at line 2, column "),
        ] {
            let error = parse(text).unwrap_err().to_string();
            assert!(
                error.contains(expected) && !error.contains("private"),
                "{error}"
            );
        }
    }

    #[test]
    fn declared_address_is_substituted_and_kept() {
        let services = parse(
            r#"version = 1
[[services]]
name = "console"
tool = "acon"
args = ["serve", "--host", "{host}", "--port", "{port}", "--origin", "http://{address}"]
address = "127.0.0.1:4317"
"#,
        )
        .unwrap();
        assert_eq!(services[0].program, Path::new("/s/bin/acon"));
        assert_eq!(
            services[0].args,
            [
                "serve",
                "--host",
                "127.0.0.1",
                "--port",
                "4317",
                "--origin",
                "http://127.0.0.1:4317"
            ]
        );
        assert_eq!(services[0].address.as_deref(), Some("127.0.0.1:4317"));
    }

    #[test]
    fn invalid_declarations_are_refused() {
        for (text, needle) in [
            (
                "version = 1\n[[services]]\nname = \"x\"\ntool = \"asuite\"",
                "recursively",
            ),
            ("version = 2", "unsupported version"),
            ("version = 1\nextra = 1", "unknown field"),
            (
                "version = 1\n[[services]]\nname = \"x\"\ntool = \"nope\"",
                "not a catalog tool",
            ),
            (
                "version = 1\n[[services]]\nname = \"Bad\"\ntool = \"acon\"",
                "must match",
            ),
            (
                "version = 1\n[[services]]\nname = \"a\"\ntool = \"acon\"\n[[services]]\nname = \"a\"\ntool = \"acon\"",
                "declared twice",
            ),
            (
                "version = 1\n[[services]]\nname = \"a\"\ntool = \"acon\"\naddress = \"0.0.0.0:80\"",
                "loopback",
            ),
            (
                "version = 1\n[[services]]\nname = \"a\"\ntool = \"acon\"\naddress = \"127.0.0.1:0\"",
                "non-zero port",
            ),
            (
                "version = 1\n[[services]]\nname = \"a\"\ntool = \"acon\"\naddress = \"127.0.0.1:1\"\n[[services]]\nname = \"b\"\ntool = \"acon\"\naddress = \"127.0.0.1:1\"",
                "already declared",
            ),
            (
                "version = 1\n[[services]]\nname = \"a\"\ntool = \"acon\"\nargs = [\"a\\u0000b\"]",
                "NUL character",
            ),
            (
                "version = 1\n[[services]]\nname = \"a\"\ntool = \"acon\"\nargs = [\"{address}\"]",
                "address is not set",
            ),
        ] {
            let error = parse(text).unwrap_err().to_string();
            assert!(error.contains(needle), "{text}: {error}");
            assert!(error.starts_with("/s/config.toml: "), "{error}");
        }
    }
}
