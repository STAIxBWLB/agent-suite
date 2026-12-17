//! Read-only Suite settings and declared services in `<suite home>/config.toml`.

use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs, io,
    net::SocketAddr,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};
use suite_catalog::{Result, catalog::Catalog};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawConfig {
    version: Option<u32>,
    #[serde(default)]
    services: Vec<RawService>,
    #[serde(default)]
    tools: Tools,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Tools {
    achan: Option<Achan>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Achan {
    workspace: Option<toml::Value>,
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

pub fn load_achan_workspace(suite_home: &Path) -> Result<Option<String>> {
    let file = suite_home.join("config.toml");
    let (_, workspace) = settings(&file, &read_config(&file)?)?;
    // A moved or unmounted achan workspace must not disable unrelated services.
    if let Some(dir) = workspace.as_deref().map(Path::new)
        && (!dir.is_absolute() || !dir.is_dir())
    {
        return Err(config_error(
            &file,
            "tools.achan.workspace must be an absolute path to an existing directory",
        ));
    }
    Ok(workspace)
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

fn settings(file: &Path, text: &str) -> Result<(Vec<RawService>, Option<String>)> {
    let raw: RawConfig = toml::from_str(text).map_err(|error| config_error(file, error))?;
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
    let workspace = match raw.tools.achan.and_then(|a| a.workspace) {
        None => None,
        Some(toml::Value::String(dir)) => Some(dir),
        Some(_) => {
            return Err(config_error(file, "tools.achan.workspace must be a string"));
        }
    };
    Ok((raw.services, workspace))
}

pub(super) fn parse_config(
    file: &Path,
    text: &str,
    suite_home: &Path,
    catalog: &Catalog,
) -> Result<Vec<Service>> {
    let (declared, _) = settings(file, text)?;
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
    fn achan_workspace_coexists_with_services() {
        let home = tempfile::tempdir().unwrap();
        let file = home.path().join("config.toml");
        let workspace = home.path().to_str().unwrap();
        let services = "version = 1\n[[services]]\nname = \"console\"\ntool = \"acon\"\n";
        fs::write(&file, services).unwrap();
        let original = load_config(home.path(), &catalog()).unwrap();
        assert!(load_achan_workspace(home.path()).unwrap().is_none());
        let combined = format!("{services}[tools.achan]\nworkspace = {workspace:?}\n");
        fs::write(&file, &combined).unwrap();
        assert_eq!(
            load_achan_workspace(home.path()).unwrap().as_deref(),
            Some(workspace)
        );
        let updated = load_config(home.path(), &catalog()).unwrap();
        assert_eq!(serde_json::json!(updated), serde_json::json!(original));
        assert_eq!(fs::read_to_string(&file).unwrap(), combined);
        for invalid in [
            "[tools.achan]\nworkspace = 1",
            "[tools.achan]\nworkdir = 1",
            "[tools.other]",
        ] {
            assert!(parse(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn achan_missing_workspace_does_not_block_services() {
        let home = tempfile::tempdir().unwrap();
        let file = home.path().join("config.toml");
        let workspace = home.path().join("project");
        fs::create_dir(&workspace).unwrap();
        let config = format!(
            "version = 1\n[[services]]\nname = \"console\"\ntool = \"acon\"\n[tools.achan]\nworkspace = {workspace:?}\n"
        );
        fs::write(&file, &config).unwrap();
        let original = load_config(home.path(), &catalog()).unwrap();
        fs::remove_dir(&workspace).unwrap();

        let services = load_config(home.path(), &catalog()).unwrap();
        assert_eq!(serde_json::json!(services), serde_json::json!(original));
        let error = load_achan_workspace(home.path()).unwrap_err().to_string();
        assert!(
            error.contains("config.toml") && error.contains("tools.achan.workspace"),
            "{error}"
        );
        assert_eq!(fs::read_to_string(&file).unwrap(), config);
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
