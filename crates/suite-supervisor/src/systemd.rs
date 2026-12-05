//! Linux `systemd --user` unit rendering and `systemctl` command lines.

use std::{
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};
use suite_catalog::Result;

pub const UNIT: &str = "agent-suite.service";

/// The root of the symlink guard: an absolute `XDG_CONFIG_HOME`, or the
/// user home when it is unset (so `~/.config` itself is checked).
pub fn guard_root(user_home: &Path) -> PathBuf {
    xdg_config_home().unwrap_or_else(|| user_home.to_path_buf())
}

/// An absolute `XDG_CONFIG_HOME`, spelled without trailing separators or
/// `.` components (so a symlink is inspected as itself, not its target).
pub fn xdg_config_home() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(|value| Path::new(&value).components().collect::<PathBuf>())
        .filter(|path| path.is_absolute())
}

/// `$XDG_CONFIG_HOME`, defaulting to `~/.config` as the user manager does.
pub fn config_home(user_home: &Path) -> PathBuf {
    xdg_config_home().unwrap_or_else(|| user_home.join(".config"))
}

/// `$XDG_CONFIG_HOME/systemd/user/agent-suite.service`.
pub fn unit_path(user_home: &Path) -> Result<PathBuf> {
    // Path::components normalizes interior "." away. Check the raw spelling
    // before a parent segment can make the component-by-component guard skip a link.
    if std::env::var_os("XDG_CONFIG_HOME").is_some_and(|value| {
        value
            .as_bytes()
            .split(|byte| *byte == b'/')
            .any(|part| matches!(part, b"." | b".."))
    }) {
        return Err("XDG_CONFIG_HOME contains a '.' or '..' component; set it to a direct absolute directory path, then retry".into());
    }
    Ok(config_home(user_home).join("systemd/user").join(UNIT))
}

/// Quote one word for a unit file: `%` doubles, `\` and `"` are escaped.
fn quote(text: &str) -> String {
    format!(
        "\"{}\"",
        text.replace('%', "%%")
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
    )
}

/// The unit that keeps `<launcher> service run` alive. The runner sets each
/// child's working directory, so the unit names none.
pub fn unit_text(
    launcher: &Path,
    suite_home: &Path,
    search_path: &str,
    hub_home: Option<&Path>,
) -> String {
    let search = quote(&format!("PATH={search_path}"));
    let hub = hub_home.map_or_else(String::new, |home| {
        format!(
            "Environment={}\n",
            quote(&format!("AGENTHUB_HOME={}", home.display()))
        )
    });
    // Environment= values are literal, but ExecStart words expand dollars.
    let launcher = quote(&launcher.display().to_string()).replace('$', "$$");
    let environment = quote(&format!("AGENT_SUITE_HOME={}", suite_home.display()));
    format!(
        "[Unit]
Description=agent-suite declared services

[Service]
Type=exec
ExecStart={launcher} service run
Environment={environment}
Environment={search}
{hub}Restart=always
RestartSec=1

[Install]
WantedBy=default.target
"
    )
}

fn systemctl(args: &[&str]) -> Vec<String> {
    ["systemctl", "--user"]
        .iter()
        .chain(args)
        .map(|arg| (*arg).to_owned())
        .collect()
}

pub fn load() -> Vec<Vec<String>> {
    vec![
        systemctl(&["daemon-reload"]),
        systemctl(&["enable", "--now", UNIT]),
    ]
}

pub fn unload() -> Vec<Vec<String>> {
    vec![systemctl(&["disable", "--now", UNIT])]
}

pub fn reload() -> Vec<String> {
    systemctl(&["daemon-reload"])
}

pub fn restart() -> Vec<String> {
    systemctl(&["restart", UNIT])
}

pub fn active_state() -> Vec<String> {
    systemctl(&["show", "--property=ActiveState", UNIT])
}

pub fn loaded() -> Vec<String> {
    systemctl(&[
        "show",
        "--property=LoadState,FragmentPath,ActiveState",
        UNIT,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn execstart_escapes_dollars_but_environment_keeps_them_literal() {
        let home = Path::new("/suite/with-${name}");
        let text = unit_text(&home.join("bin/asuite"), home, "/tools/$bin", Some(home));
        for expected in [
            r#"ExecStart="/suite/with-$${name}/bin/asuite" service run"#,
            r#"Environment="AGENT_SUITE_HOME=/suite/with-${name}""#,
            r#"Environment="AGENTHUB_HOME=/suite/with-${name}""#,
            r#"Environment="PATH=/tools/$bin""#,
        ] {
            assert!(text.lines().any(|line| line == expected), "{text}");
        }
    }
}
