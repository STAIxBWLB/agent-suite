//! Host integration contract from the tagged agent-hosts package.

pub mod console;
pub mod entry;
mod fs_safe;
pub mod hooks;
pub mod hosts;
mod json;
pub mod launcher;
pub mod paths;
pub mod receipt;
mod receipt_legacy;
pub mod skills;
mod toml;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Debug)]
pub struct Refusal {
    pub code: &'static str,
    pub file: std::path::PathBuf,
    pub reason: String,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}: {} ({})",
            self.file.display(),
            self.reason,
            self.code
        )?;
        write!(f, ". {}", refusal_next_step(self.code))
    }
}

pub fn refusal_next_step(code: &str) -> &'static str {
    next_step(code)
        .unwrap_or("Inspect the reported path or settings, then rerun asuite sync to preview.")
}

fn next_step(code: &str) -> Option<&'static str> {
    Some(match code {
        "arev-setup-receipt" => {
            "Run arev setup console --undo before asuite sync --hosts console --tools arev --apply."
        }
        "changed-since-preview" | "file-changed" => {
            "Rerun asuite sync to preview the current state before retrying."
        }
        "console-module-unsafe" => {
            "Inspect the named path with ls -ld; Suite does not change the modes of an installed package."
        }
        "empty-override" | "relative-override" | "invalid-skill-override" => {
            "Set the named override to an absolute path accepted by the host, or unset it and retry."
        }
        "invalid-configuration" | "jcode-interpolation" | "size-limit" => {
            "Correct the named configuration file, then rerun the preview."
        }
        "invalid-entry" | "invalid-target" => {
            "Check the selected host and tool and rerun the preview with corrected options or package metadata."
        }
        "invalid-receipt" => {
            "Inspect the named receipt and restore a valid copy from backup before retrying."
        }
        "lock-held" => "Wait for the operation holding the reported lock to finish, then retry.",
        "managed-entry-changed" => {
            "Compare the named entry or link with its receipt and reconcile the difference before retrying."
        }
        "opencode-config-route" | "opencode-merged-config" => {
            "Review the OpenCode config overrides and rerun the preview against the reported config."
        }
        "pending-operation" => {
            "If the reason names a receipt image, restore the file from it first, otherwise reconcile the file with its receipt; then rerun the interrupted command."
        }
        "profile-root-changed" => {
            "Select the original host profile or skill root recorded in the receipt, then retry."
        }
        "skill-tool-marker" => {
            "Left in place; remove it with the owning tool's own undo, then rerun asuite sync to link it."
        }
        "foreign-skill-link" | "unmanaged-skill-target" => {
            "Manage the named skill through its current owner or select a different skill."
        }
        "suite-managed" => "Use asuite sync to manage the named entry.",
        "system-reserved-skill" => {
            "Leave the reserved host skill in place and select a different skill."
        }
        "unsafe-path" => {
            "Check the named path and use an absolute path with supported file types and no symlink components."
        }
        "io-error" => {
            "Check that the reported path exists and its permissions allow the operation, then retry."
        }
        _ => return None,
    })
}

impl std::error::Error for Refusal {}

pub(crate) fn refuse(
    code: &'static str,
    file: &std::path::Path,
    reason: impl Into<String>,
) -> Box<dyn std::error::Error + Send + Sync> {
    Box::new(Refusal {
        code,
        file: file.to_owned(),
        reason: reason.into(),
    })
}

fn edit_bytes(mut text: String, mut edits: Vec<(std::ops::Range<usize>, String)>) -> String {
    edits.sort_by_key(|(range, _)| std::cmp::Reverse((range.start, range.end)));
    for (range, replacement) in edits {
        text.replace_range(range, &replacement);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::next_step;
    use std::{fs, path::Path};

    fn check_refusals(directory: &Path) {
        for entry in fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                check_refusals(&path);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                let source = fs::read_to_string(&path).unwrap();
                for prefix in ["refuse(", "code:", ".code = Some("] {
                    for rest in source.split(prefix).skip(1) {
                        if let Some((code, _)) = rest
                            .trim_start()
                            .strip_prefix('"')
                            .and_then(|literal| literal.split_once('"'))
                            && code
                                .bytes()
                                .all(|byte| byte.is_ascii_lowercase() || byte == b'-')
                        {
                            assert!(
                                next_step(code).is_some(),
                                "{}: missing next step for {code}",
                                path.display()
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn host_and_cli_refusal_codes_have_recovery_steps() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        check_refusals(&root.join("src"));
        check_refusals(&root.join("../suite-cli/src"));
        // Link inspection chooses this code dynamically for a link without a receipt.
        assert!(next_step("foreign-skill-link").is_some());
    }
}
