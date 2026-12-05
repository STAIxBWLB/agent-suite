//! Linux `systemd --user` unit rendering and `systemctl` command lines.

use std::path::{Path, PathBuf};

pub const UNIT: &str = "agent-suite.service";

/// `$XDG_CONFIG_HOME/systemd/user/agent-suite.service`, with
/// `XDG_CONFIG_HOME` defaulting to `~/.config` as the user manager does.
pub fn unit_path(user_home: &Path) -> PathBuf {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| user_home.join(".config"));
    config.join("systemd/user").join(UNIT)
}

/// Symlinks to the unit under `*.wants`, `*.requires` or `*.upholds` in the
/// unit directory other than the one `enable` creates from `[Install]`.
pub fn foreign_links(unit: &Path) -> std::io::Result<Vec<PathBuf>> {
    let Some(directory) = unit.parent() else {
        return Ok(Vec::new());
    };
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let own = directory.join("default.target.wants").join(UNIT);
    let mut foreign = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !entry.file_type()?.is_dir()
            || ![".wants", ".requires", ".upholds"]
                .iter()
                .any(|suffix| name.ends_with(suffix))
        {
            continue;
        }
        let link = entry.path().join(UNIT);
        if link != own && std::fs::symlink_metadata(&link).is_ok() {
            foreign.push(link);
        }
    }
    foreign.sort();
    Ok(foreign)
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
pub fn unit_text(launcher: &Path, suite_home: &Path, search_path: &str) -> String {
    let search = quote(&format!("PATH={search_path}"));
    let launcher = quote(&launcher.display().to_string());
    let environment = quote(&format!("AGENT_SUITE_HOME={}", suite_home.display()));
    format!(
        "[Unit]
Description=agent-suite declared services

[Service]
ExecStart={launcher} service run
Environment={environment}
Environment={search}
Restart=always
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

pub fn loaded() -> Vec<String> {
    systemctl(&["show", "--property=LoadState,FragmentPath", UNIT])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_install_link_is_owned() {
        let temp = tempfile::tempdir().unwrap();
        let unit = temp.path().join(UNIT);
        std::fs::write(&unit, "x").unwrap();
        let own = temp.path().join("default.target.wants");
        std::fs::create_dir(&own).unwrap();
        std::os::unix::fs::symlink(&unit, own.join(UNIT)).unwrap();
        assert!(foreign_links(&unit).unwrap().is_empty());
        let other = temp.path().join("timers.target.wants");
        std::fs::create_dir(&other).unwrap();
        std::os::unix::fs::symlink(&unit, other.join(UNIT)).unwrap();
        assert_eq!(foreign_links(&unit).unwrap(), [other.join(UNIT)]);
    }
}
