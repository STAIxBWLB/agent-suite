//! Linux `systemd --user` unit rendering and `systemctl` command lines.

use std::path::{Path, PathBuf};

pub const UNIT: &str = "agent-suite.service";

/// The root of the symlink guard: an absolute `XDG_CONFIG_HOME`, or the
/// user home when it is unset (so `~/.config` itself is checked).
pub fn guard_root(user_home: &Path) -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| user_home.to_path_buf())
}

/// `$XDG_CONFIG_HOME`, defaulting to `~/.config` as the user manager does.
pub fn config_home(user_home: &Path) -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| user_home.join(".config"))
}

/// `$XDG_CONFIG_HOME/systemd/user/agent-suite.service`.
pub fn unit_path(user_home: &Path) -> PathBuf {
    config_home(user_home).join("systemd/user").join(UNIT)
}

/// Whether `link` resolves to `unit`. With `exact`, only the full target
/// counts; otherwise a target with the unit's file name also counts.
pub fn points_at(link: &Path, unit: &Path, exact: bool) -> bool {
    std::fs::read_link(link).is_ok_and(|target| {
        let target = if target.is_absolute() {
            target
        } else {
            link.parent()
                .map_or(target.clone(), |parent| parent.join(&target))
        };
        // Follow the whole chain physically, as systemd does.
        let resolved = std::fs::canonicalize(link)
            .ok()
            .zip(std::fs::canonicalize(unit).ok())
            .is_some_and(|(left, right)| left == right);
        if exact {
            return resolved;
        }
        // systemd also matches the basename of the fully chased destination,
        // even when that destination does not exist.
        // A chain that cannot be followed is treated as reaching the unit.
        let chased_name = chase(link).is_none_or(|path| path.file_name() == unit.file_name());
        resolved
            || chased_name
            || normalize(&target) == normalize(unit)
            || target.file_name() == unit.file_name()
    })
}

/// Follow a link chain hop by hop, like systemd's `CHASE_NONEXISTENT`: the
/// result is the last path reached, which need not exist. Each hop resolves
/// its directory physically (symlinks before `..`). `None` when a hop's
/// directory cannot be resolved or the chain is too long.
fn chase(link: &Path) -> Option<PathBuf> {
    let mut path = link.to_path_buf();
    for _ in 0..32 {
        let Ok(target) = std::fs::read_link(&path) else {
            return Some(path);
        };
        let joined = if target.is_absolute() {
            target
        } else {
            path.parent()?.join(target)
        };
        path = match joined.file_name() {
            Some(name) => std::fs::canonicalize(joined.parent()?).ok()?.join(name),
            // Ends in `..` or `.`: the whole path is a directory.
            None => std::fs::canonicalize(&joined).ok()?,
        };
    }
    None
}

/// Resolve `.` and `..` lexically, without following links.
fn normalize(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// The link `enable` creates from `[Install] WantedBy=default.target`.
pub fn install_link(unit: &Path) -> PathBuf {
    unit.parent()
        .unwrap_or(Path::new("/"))
        .join("default.target.wants")
        .join(UNIT)
}

/// Links `systemctl disable` would remove besides the one `enable` creates
/// from `[Install]`: any symlink anywhere below the unit directory (without
/// following directory links) that is named after the unit or points at it.
pub fn foreign_links(unit: &Path) -> std::io::Result<Vec<PathBuf>> {
    let Some(directory) = unit.parent() else {
        return Ok(Vec::new());
    };
    let own = install_link(unit);
    let mut foreign = Vec::new();
    let mut pending = vec![directory.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            let kind = entry.file_type()?;
            if kind.is_symlink() {
                if path != own && (entry.file_name() == UNIT || points_at(&path, unit, false)) {
                    foreign.push(path);
                }
            } else if kind.is_dir() {
                pending.push(path);
            }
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
    let launcher = quote(&launcher.display().to_string());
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
        // `--no-reload`: only the explicit, rechecked reload may load the unit.
        systemctl(&["enable", "--now", "--no-reload", UNIT]),
    ]
}

pub fn unload() -> Vec<Vec<String>> {
    vec![systemctl(&["disable", "--now", "--no-reload", UNIT])]
}

pub fn reload() -> Vec<String> {
    systemctl(&["daemon-reload"])
}

pub fn restart() -> Vec<String> {
    systemctl(&["restart", UNIT])
}

pub fn is_enabled() -> Vec<String> {
    systemctl(&["is-enabled", UNIT])
}

pub fn show_environment() -> Vec<String> {
    systemctl(&["show-environment"])
}

pub fn active_state() -> Vec<String> {
    systemctl(&["show", "--property=ActiveState", UNIT])
}

pub fn drop_ins() -> Vec<String> {
    systemctl(&["show", "--property=DropInPaths", UNIT])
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
        let alias = temp.path().join("suite-alias.service");
        std::os::unix::fs::symlink(&unit, &alias).unwrap();
        assert_eq!(
            foreign_links(&unit).unwrap(),
            [alias.clone(), other.join(UNIT)]
        );
        let wants = temp.path().join("default.target.wants");
        std::fs::remove_file(wants.join(UNIT)).unwrap();
        std::os::unix::fs::symlink(format!("../{UNIT}"), wants.join(UNIT)).unwrap();
        assert!(points_at(&wants.join(UNIT), &unit, true));
        let deep = temp.path().join("a/b");
        std::fs::create_dir_all(&deep).unwrap();
        std::os::unix::fs::symlink(&unit, deep.join("backup.service")).unwrap();
        assert_eq!(foreign_links(&unit).unwrap().len(), 3);
    }
}

#[cfg(test)]
mod chain_tests {
    use super::*;

    #[test]
    fn an_alias_chain_through_another_directory_is_foreign() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let units = root.join("units");
        std::fs::create_dir(&units).unwrap();
        let unit = units.join(UNIT);
        std::fs::write(&unit, "x").unwrap();
        let outside = root.join("outside.service");
        std::os::unix::fs::symlink(&unit, &outside).unwrap();
        let local = units.join("local.service");
        std::os::unix::fs::symlink(&outside, &local).unwrap();
        assert_eq!(foreign_links(&unit).unwrap(), std::slice::from_ref(&local));
        // A chain whose final destination only shares the unit's name.
        let elsewhere = root.join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::write(elsewhere.join(UNIT), "y").unwrap();
        let middle = root.join("middle.service");
        std::os::unix::fs::symlink(elsewhere.join(UNIT), &middle).unwrap();
        let chased = units.join("chased.service");
        std::os::unix::fs::symlink(&middle, &chased).unwrap();
        assert_eq!(
            foreign_links(&unit).unwrap(),
            [chased.clone(), local.clone()]
        );
        // A chain that ends at a missing file with the unit's name.
        let dangling = units.join("dangling.service");
        let hop = root.join("hop.service");
        std::os::unix::fs::symlink(root.join("gone").join(UNIT), &hop).unwrap();
        std::os::unix::fs::symlink(&hop, &dangling).unwrap();
        assert_eq!(
            foreign_links(&unit).unwrap(),
            [chased.clone(), dangling.clone(), local.clone()]
        );
        // A directory symlink followed by `..` is resolved physically.
        let deep = root.join("deep/inner");
        std::fs::create_dir_all(&deep).unwrap();
        let jump = units.join("jump");
        std::os::unix::fs::symlink(&deep, &jump).unwrap();
        let physical = units.join("physical.service");
        std::os::unix::fs::symlink(format!("jump/../{UNIT}"), &physical).unwrap();
        assert!(foreign_links(&unit).unwrap().contains(&physical));
    }
}
