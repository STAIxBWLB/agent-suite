//! Linux `systemd --user` unit rendering and `systemctl` command lines.

use std::path::{Path, PathBuf};

pub const UNIT: &str = "agent-suite.service";

/// `~/.config/systemd/user/agent-suite.service`.
pub fn unit_path(user_home: &Path) -> PathBuf {
    user_home.join(".config/systemd/user").join(UNIT)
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
