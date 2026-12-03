use serde::Serialize;
use std::{collections::BTreeMap, env, io, path::Path, process};

#[derive(Serialize)]
struct Hello<'a> {
    v: u8,
    tool: &'a str,
    version: &'a str,
    cwd: &'a str,
    env: BTreeMap<&'a str, String>,
    pid: u32,
}

pub(crate) fn hello_frame(
    tool: &str,
    version: &str,
    cwd: &Path,
    allowlist: &[String],
) -> io::Result<Vec<u8>> {
    let cwd = cwd.canonicalize()?;
    encode(tool, version, &cwd, allowlist, process::id(), |name| {
        env::var(name)
    })
}

fn encode<'a>(
    tool: &'a str,
    version: &'a str,
    cwd: &Path,
    allowlist: &'a [String],
    pid: u32,
    lookup: impl Fn(&str) -> Result<String, env::VarError>,
) -> io::Result<Vec<u8>> {
    let cwd = cwd
        .to_str()
        .filter(|value| cwd.is_absolute() && !value.contains('\0'))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "socket hello needs an absolute UTF-8 working directory; use a directory with a UTF-8 path"))?;
    let mut environment = BTreeMap::new();
    for name in allowlist {
        if name.is_empty() || name.contains(['=', '\0']) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "invalid MCP environment name {name:?}; check mcp.env in the tool manifest"
                ),
            ));
        }
        match lookup(name) {
            Ok(value) => {
                environment.insert(name.as_str(), value);
            }
            Err(env::VarError::NotPresent) => {}
            Err(env::VarError::NotUnicode(_)) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "MCP environment value for {name:?} is not UTF-8; unset it or supply a UTF-8 value"
                    ),
                ));
            }
        }
    }
    let hello = Hello {
        v: 1,
        tool,
        version,
        cwd,
        env: environment,
        pid,
    };
    let mut frame = serde_json::to_vec(&hello).map_err(io::Error::other)?;
    frame.push(b'\n');
    Ok(frame)
}

#[cfg(test)]
mod tests {
    use super::encode;
    use serde_json::{Value, json};
    use std::{env, path::Path};

    #[test]
    fn encodes_exact_contract_and_only_present_allowlisted_environment() {
        let fixtures = include_str!("../../../vendor/mcp-stdio/fixtures/v1/socket/hello.jsonl");
        let incomplete = fixtures
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .find(|fixture| fixture["id"] == "incomplete")
            .unwrap();
        let plain = encode("fixture", "1", Path::new("/fixture"), &[], 12, |_| {
            Err(env::VarError::NotPresent)
        })
        .unwrap();
        assert_eq!(
            &plain[..plain.len() - 1],
            incomplete["input"].as_str().unwrap().as_bytes()
        );
        assert_eq!(plain.last(), Some(&b'\n'));

        let frame = encode(
            "fixture",
            "1",
            Path::new("/project"),
            &["PRESENT".into(), "ABSENT".into()],
            42,
            |key| match key {
                "PRESENT" => Ok(String::new()),
                "ABSENT" => Err(env::VarError::NotPresent),
                _ => panic!("looked up an unlisted key"),
            },
        )
        .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&frame).unwrap(),
            json!({"v": 1, "tool": "fixture", "version": "1", "cwd": "/project", "env": {"PRESENT": ""}, "pid": 42})
        );
    }
}
