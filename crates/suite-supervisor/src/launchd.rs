//! macOS LaunchAgent rendering and `launchctl` command lines.

use crate::service::LABEL;
use std::path::{Path, PathBuf};

/// `~/Library/LaunchAgents/ai.staix.agent-suite.plist`.
pub fn unit_path(user_home: &Path) -> PathBuf {
    user_home
        .join("Library/LaunchAgents")
        .join(format!("{LABEL}.plist"))
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// The plist that keeps `<launcher> service run` alive.
pub fn unit_text(
    launcher: &Path,
    suite_home: &Path,
    search_path: &str,
    hub_home: Option<&Path>,
) -> String {
    let search_path = escape(search_path);
    let hub = hub_home.map_or_else(String::new, |home| {
        format!(
            "\n    <key>AGENTHUB_HOME</key>\n    <string>{}</string>",
            escape(&home.display().to_string())
        )
    });
    let launcher = escape(&launcher.display().to_string());
    let suite = escape(&suite_home.display().to_string());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{LABEL}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{launcher}</string>
    <string>service</string>
    <string>run</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>AGENT_SUITE_HOME</key>
    <string>{suite}</string>
    <key>PATH</key>
    <string>{search_path}</string>{hub}
  </dict>
  <key>WorkingDirectory</key>
  <string>{suite}</string>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
  <key>StandardOutPath</key>
  <string>{suite}/logs/service.log</string>
  <key>StandardErrorPath</key>
  <string>{suite}/logs/service.log</string>
</dict>
</plist>
"#
    )
}

fn target(uid: u32) -> String {
    format!("gui/{uid}/{LABEL}")
}

pub fn load(unit: &Path, uid: u32) -> Vec<Vec<String>> {
    vec![vec![
        "launchctl".into(),
        "bootstrap".into(),
        format!("gui/{uid}"),
        unit.display().to_string(),
    ]]
}

pub fn unload(uid: u32) -> Vec<Vec<String>> {
    vec![vec!["launchctl".into(), "bootout".into(), target(uid)]]
}

pub fn restart(uid: u32) -> Vec<String> {
    vec![
        "launchctl".into(),
        "kickstart".into(),
        "-k".into(),
        target(uid),
    ]
}

pub fn loaded(uid: u32) -> Vec<String> {
    vec!["launchctl".into(), "print".into(), target(uid)]
}
