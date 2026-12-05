//! Identify direct hand-written units for services declared in the suite.

use super::HandUnit;
use crate::{service, systemd};
use std::{
    fs, io,
    path::{Path, PathBuf},
};
use suite_catalog::{Result, catalog::Catalog, store::Store};

pub(super) fn list(home: &Path, store: &Store, catalog: &Catalog) -> Result<Vec<HandUnit>> {
    let services = service::load_config(store.home(), catalog)?;
    if services.is_empty() {
        return Ok(Vec::new());
    }
    let (root, suffix, suite_unit) = if cfg!(target_os = "macos") {
        (
            home.join("Library/LaunchAgents"),
            "plist",
            PathBuf::from("ai.staix.agent-suite.plist"),
        )
    } else {
        let unit = systemd::unit_path(home)?;
        (
            unit.parent()
                .ok_or("systemd unit has no parent")?
                .to_owned(),
            "service",
            PathBuf::from(systemd::UNIT),
        )
    };
    let entries = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(format!(
                "read {}: {error}. Check the unit directory, then retry adoption.",
                root.display()
            )
            .into());
        }
    };
    let mut units = Vec::new();
    for entry in entries {
        let entry = entry?;
        let file = entry.path();
        if !entry.file_type()?.is_file()
            || file.extension().is_none_or(|ext| ext != suffix)
            || file.file_name() == Some(suite_unit.as_os_str())
        {
            continue;
        }
        let Some(arguments) = (if cfg!(target_os = "macos") {
            launchd_arguments(&file)?
        } else {
            systemd_arguments(&file)?
        }) else {
            continue;
        };
        let Some((program, args)) = arguments.split_first() else {
            continue;
        };
        if services.iter().any(|service| {
            Path::new(program)
                .file_name()
                .is_some_and(|binary| binary == service.tool.as_str())
                && args == service.args
        }) {
            let unload = if cfg!(target_os = "macos") {
                // SAFETY: getuid takes no arguments and always succeeds.
                vec![
                    "launchctl".into(),
                    "bootout".into(),
                    format!("gui/{}", unsafe { libc::getuid() }),
                    file.display().to_string(),
                ]
            } else {
                vec![
                    "systemctl".into(),
                    "--user".into(),
                    "disable".into(),
                    "--now".into(),
                    "--".into(),
                    entry.file_name().to_string_lossy().into_owned(),
                ]
            };
            units.push(HandUnit { path: file, unload });
        }
    }
    units.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(units)
}

fn launchd_arguments(path: &Path) -> Result<Option<Vec<String>>> {
    use serde::Deserialize;

    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Unit {
        program: Option<String>,
        program_arguments: Option<Vec<String>>,
    }

    // macOS's plist reader handles both the XML and binary formats. This
    // invocation only reads the candidate and writes its JSON to stdout.
    let output = std::process::Command::new("/usr/bin/plutil")
        .args(["-convert", "json", "-o", "-", "--"])
        .arg(path)
        .output()?;
    if !output.status.success() {
        return Ok(None);
    }
    let Ok(unit) = serde_json::from_slice::<Unit>(&output.stdout) else {
        return Ok(None);
    };
    let mut args = unit.program_arguments.unwrap_or_default();
    if let Some(program) = unit.program {
        if let Some(first) = args.first_mut() {
            *first = program;
        } else {
            args.push(program);
        }
    }
    Ok(Some(args))
}

fn systemd_arguments(path: &Path) -> Result<Option<Vec<String>>> {
    use std::{io::Read, os::unix::fs::OpenOptionsExt};
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Ok(None);
    }
    let mut text = String::new();
    file.take(65_537).read_to_string(&mut text)?;
    if text.len() > 65_536 {
        return Ok(None);
    }
    let mut service = false;
    let mut starts = Vec::new();
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            service = line == "[Service]";
        } else if service
            && let Some((key, value)) = line.split_once('=')
            && key.trim() == "ExecStart"
        {
            let value = value.trim();
            if value.is_empty() {
                starts.clear();
            } else {
                starts.push(value);
            }
        }
    }
    let [command] = starts.as_slice() else {
        return Ok(None);
    };
    Ok(unit_words(command))
}

/// Only direct command lines with resolved literal arguments are attributed.
/// Shell wrappers or unit specifiers require manual inspection.
fn unit_words(command: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    let mut started = false;
    for ch in command.chars() {
        if matches!(ch, '\\' | '$' | '%') {
            return None;
        }
        if quote == Some(ch) {
            quote = None;
        } else if quote.is_none() && matches!(ch, '\'' | '"') {
            quote = Some(ch);
            started = true;
        } else if quote.is_none() && ch.is_whitespace() {
            if started {
                words.push(std::mem::take(&mut word));
                started = false;
            }
        } else {
            started = true;
            word.push(ch);
        }
    }
    if quote.is_some() {
        return None;
    }
    if started {
        words.push(word);
    }
    if words.first()?.starts_with(['-', '+', ':', '!', '@', '|']) {
        return None;
    }
    Some(words)
}
