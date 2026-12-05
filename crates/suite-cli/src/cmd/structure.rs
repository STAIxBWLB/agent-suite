use clap::Subcommand;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    ffi::CString,
    fs::{File, OpenOptions},
    io::{self, Read},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt},
        },
    },
    path::{Component, Path, PathBuf},
    process,
};
use suite_catalog::Result;

use super::{print_report, report, write_json};

const CONFIG: &str = ".agenthub/sdlc.toml";
const SNIPPET: &str = r#"[structure] | roots = ["src"] | max_lines = 800 | max_bytes = 65536 | shared = [] | baseline = "structure-baseline.json" | grow = "warn""#;
const SPLIT_MODULE: &str = "Put the new code in its own module and wire it here.";
const TRIM_BASELINE: &str = "Run ahub structure baseline --write and commit the smaller baseline.";
const SKIPPED: &[&str] = &["shared-name", "cycle"];
const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

#[derive(Subcommand)]
pub(super) enum Command {
    /// Check tracked file sizes against the project budget.
    Check {
        #[arg(long, value_name = "DIR")]
        project: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Deserialize)]
struct Config {
    structure: Option<Rules>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rules {
    roots: Vec<String>,
    max_lines: u64,
    max_bytes: u64,
    shared: Vec<String>,
    baseline: String,
    grow: Grow,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Grow {
    Warn,
    Refuse,
}

impl Rules {
    fn validate(&self) -> Result<()> {
        let invalid_chars = regex::Regex::new(r"[\p{Cc}\p{Cf}\\]")?;
        let valid_path = |path: &str, literal: bool| {
            let invalid = path.is_empty()
                || path.encode_utf16().count() > 200
                || invalid_chars.is_match(path)
                || matches!(path.as_bytes(), [letter, b':', ..] if letter.is_ascii_alphabetic())
                || (literal && path.contains(['*', '?']));
            !invalid
                && path.split('/').all(|part| {
                    !matches!(part, "" | "." | "..") && (!part.contains("**") || part == "**")
                })
        };
        let valid_paths = |paths: &[String], literal| {
            paths.len() <= 32
                && paths.iter().collect::<BTreeSet<_>>().len() == paths.len()
                && paths.iter().all(|path| valid_path(path, literal))
        };
        if self.roots.is_empty() || !valid_paths(&self.roots, true) {
            return Err(
                "structure.roots needs one or more unique literal repository-relative paths".into(),
            );
        }
        if !valid_paths(&self.shared, false) {
            return Err("structure.shared needs unique repository-relative patterns".into());
        }
        if !valid_path(&self.baseline, true) {
            return Err("structure.baseline needs a literal repository-relative path".into());
        }
        if !(1..=MAX_SAFE_INTEGER).contains(&self.max_lines)
            || !(1..=MAX_SAFE_INTEGER).contains(&self.max_bytes)
        {
            return Err("structure.max_lines and max_bytes must be positive safe integers".into());
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Deserialize)]
struct Size {
    lines: u64,
    bytes: u64,
}

impl Size {
    fn exceeds(self, ceiling: Self) -> bool {
        self.lines > ceiling.lines || self.bytes > ceiling.bytes
    }
}

impl std::fmt::Display for Size {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{} lines, {} bytes", self.lines, self.bytes)
    }
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Baseline {
    sizes: BTreeMap<String, Size>,
    shared_names: Vec<String>,
}

#[derive(Serialize)]
struct Finding {
    kind: &'static str,
    path: String,
    detail: String,
    next: &'static str,
}

#[derive(Default, Serialize)]
struct Check {
    findings: Vec<Finding>,
    warnings: Vec<Finding>,
    skipped: &'static [&'static str],
}

pub(super) fn run(command: Command) -> Result<()> {
    let Command::Check { project, json } = command;
    let root = project.map_or_else(env::current_dir, Ok)?;
    let root = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(&root)
        .map_err(|error| {
            format!(
                "Cannot open project {}: {error}. Pass an existing directory with --project.",
                root.display()
            )
        })?;
    if !root.metadata()?.is_dir() {
        return Err(
            "The structure project is not a directory. Pass a directory with --project.".into(),
        );
    }
    let checked = scan(&root).map_err(|error| {
        format!("{error}. Check [structure] in {CONFIG} and rerun asuite structure check.")
    })?;
    let (mut output, color) = report();
    let Some(checked) = checked else {
        output.line(&format!(
            "Structure rules are not configured. Add to {CONFIG} (replace each | with a newline): {SNIPPET}"
        ))?;
        return print_report(&output, color);
    };
    if json {
        write_json(&checked)?;
    } else {
        for (severity, findings) in [
            ("warning", &checked.warnings),
            ("finding", &checked.findings),
        ] {
            for item in findings {
                output.line(&format!(
                    "{severity} {} {}: {}. {}",
                    item.kind, item.path, item.detail, item.next
                ))?;
            }
        }
        if checked.findings.is_empty() && checked.warnings.is_empty() {
            output.line("Structure check passed.")?;
        }
        for kind in checked.skipped {
            output.line(&format!("Skipped {kind}."))?;
        }
        print_report(&output, color)?;
    }
    if checked.findings.is_empty() {
        Ok(())
    } else {
        Err("Structure check found budget violations. Follow the next steps in the report".into())
    }
}

fn scan(root: &File) -> Result<Option<Check>> {
    let Some(mut file) = open_regular(root, Path::new(CONFIG))? else {
        return Ok(None);
    };
    let mut source = String::new();
    file.read_to_string(&mut source)?;
    let config = toml::from_str::<Config>(&source)?;
    let Some(rules) = config.structure else {
        return Ok(None);
    };
    rules.validate()?;
    let baseline = read_baseline(root, &rules.baseline)?;
    let files = tracked_files(root, &rules.roots)?
        .into_iter()
        .filter(|path| {
            path != &rules.baseline
                && path
                    .strip_suffix(".lock")
                    .is_none_or(|name| name != rules.baseline)
        })
        .filter_map(|path| match open_regular(root, Path::new(&path)) {
            Ok(Some(file)) => Some(
                measure(file)
                    .map(|size| (path.clone(), size))
                    .map_err(|error| format!("Cannot measure {path}: {error}").into()),
            ),
            Ok(None) => None,
            Err(error)
                if matches!(
                    error.raw_os_error(),
                    Some(libc::ELOOP | libc::ENOTDIR | libc::EISDIR)
                ) =>
            {
                None
            }
            Err(error) => Some(Err(
                format!("Cannot open tracked file {path}: {error}").into()
            )),
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Some(check_budget(&rules, &baseline, files)))
}

fn read_baseline(root: &File, path: &str) -> Result<Baseline> {
    let invalid = || {
        format!(
            "Structure baseline {path} must be a regular JSON file with sizes and sharedNames. Restore a valid baseline from version control"
        )
    };
    let Some(file) =
        open_regular(root, Path::new(path)).map_err(|error| format!("{} ({error})", invalid()))?
    else {
        return Ok(Baseline::default());
    };
    if file.metadata()?.nlink() != 1 {
        return Err(invalid().into());
    }
    let baseline: Baseline = serde_json::from_reader(file).map_err(|_| invalid())?;
    if baseline
        .sizes
        .values()
        .any(|size| size.lines > MAX_SAFE_INTEGER || size.bytes > MAX_SAFE_INTEGER)
        || baseline
            .shared_names
            .iter()
            .any(|name| serde_json::from_str::<[String; 2]>(name).is_err())
    {
        return Err(invalid().into());
    }
    Ok(baseline)
}

fn tracked_files(root: &File, roots: &[String]) -> Result<BTreeSet<String>> {
    // Git's cwd is the open directory, rather than a path that might have been
    // redirected since we opened it. pre_exec only calls the async-signal-safe fchdir.
    use std::os::unix::process::CommandExt;
    let git = |args: &[&str]| -> io::Result<process::Output> {
        let mut command = process::Command::new("git");
        let fd = root.as_raw_fd();
        command.args(args).env("LC_ALL", "C");
        for (key, _) in
            env::vars_os().filter(|(key, _)| key.as_encoded_bytes().starts_with(b"GIT_"))
        {
            command.env_remove(key);
        }
        // SAFETY: root remains open until output() returns and fchdir takes only the descriptor.
        unsafe {
            command.pre_exec(move || {
                if libc::fchdir(fd) == 0 {
                    Ok(())
                } else {
                    Err(io::Error::last_os_error())
                }
            });
        }
        command.output()
    };
    let prefix = git(&["rev-parse", "--show-prefix"])?;
    if !prefix.status.success() || prefix.stdout != b"\n" {
        return Err(
            "Cannot list tracked structure files. Use --project with the root of a Git worktree"
                .into(),
        );
    }
    let mut args = vec!["--literal-pathspecs", "ls-files", "-z", "--cached", "--"];
    args.extend(roots.iter().map(String::as_str));
    let listed = git(&args)?;
    if !listed.status.success() {
        return Err("Could not list tracked structure files. Check Git and the worktree index, then rerun asuite structure check".into());
    }
    Ok(std::str::from_utf8(&listed.stdout)
        .map_err(
            |_| "Git listed a non-UTF-8 path. Rename the path to UTF-8 or narrow structure.roots",
        )?
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(str::to_owned)
        .collect())
}

fn open_regular(root: &File, path: &Path) -> io::Result<Option<File>> {
    let mut components = path.components().peekable();
    let mut directory = None;
    while let Some(component) = components.next() {
        let Component::Normal(name) = component else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a repository-relative path",
            ));
        };
        let name = CString::new(name.as_bytes())?;
        let leaf = components.peek().is_none();
        let parent = directory.as_ref().unwrap_or(root);
        let flags = if leaf {
            libc::O_NONBLOCK
        } else {
            libc::O_DIRECTORY
        };
        // SAFETY: name is NUL-terminated and parent owns a live directory descriptor.
        let fd = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                name.as_ptr(),
                flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            let error = io::Error::last_os_error();
            return if error.kind() == io::ErrorKind::NotFound {
                Ok(None)
            } else {
                Err(error)
            };
        }
        // SAFETY: openat returned a new owned descriptor.
        let file = unsafe { File::from_raw_fd(fd) };
        if leaf {
            if !file.metadata()?.is_file() {
                return Err(io::Error::from_raw_os_error(libc::EISDIR));
            }
            return Ok(Some(file));
        }
        directory = Some(file);
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        "empty repository-relative path",
    ))
}

fn measure(mut file: File) -> io::Result<Size> {
    let mut size = Size { lines: 0, bytes: 0 };
    let mut buffer = [0; 8192];
    let mut previous = None;
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        size.bytes += count as u64;
        for &byte in &buffer[..count] {
            size.lines += u64::from(byte == b'\r' || (byte == b'\n' && previous != Some(b'\r')));
            previous = Some(byte);
        }
    }
    size.lines += u64::from(previous.is_some_and(|byte| !matches!(byte, b'\r' | b'\n')));
    Ok(size)
}

fn check_budget(
    rules: &Rules,
    baseline: &Baseline,
    files: impl IntoIterator<Item = (String, Size)>,
) -> Check {
    let mut result = Check {
        skipped: SKIPPED,
        ..Check::default()
    };
    let limit = Size {
        lines: rules.max_lines,
        bytes: rules.max_bytes,
    };
    let mut oversized = BTreeSet::new();
    for (path, size) in files {
        if !rules
            .roots
            .iter()
            .any(|root| Path::new(&path).starts_with(root))
            || !size.exceeds(limit)
        {
            continue;
        }
        oversized.insert(path.clone());
        match baseline.sizes.get(&path) {
            None => result.findings.push(Finding {
                kind: "size",
                path,
                detail: format!("{size} exceeds the configured budget"),
                next: SPLIT_MODULE,
            }),
            Some(&ceiling) if size.exceeds(ceiling) => {
                let items = if rules.grow == Grow::Warn {
                    &mut result.warnings
                } else {
                    &mut result.findings
                };
                items.push(Finding {
                    kind: "growth",
                    path,
                    detail: format!("{size} exceeds the baseline of {ceiling}"),
                    next: SPLIT_MODULE,
                });
            }
            Some(_) => {}
        }
    }
    for path in baseline
        .sizes
        .keys()
        .filter(|path| !oversized.contains(*path))
    {
        result.findings.push(Finding {
            kind: "size",
            path: path.clone(),
            detail: "Stale size baseline entry".into(),
            next: TRIM_BASELINE,
        });
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct FixtureRules {
        roots: Vec<String>,
        max_lines: u64,
        max_bytes: u64,
        shared: Vec<String>,
        baseline: String,
        grow: Grow,
    }

    #[derive(Deserialize)]
    struct FixtureFile {
        path: String,
        #[serde(flatten)]
        size: Size,
    }

    #[derive(Deserialize)]
    struct Fixture {
        rules: FixtureRules,
        baseline: Baseline,
        files: Vec<FixtureFile>,
        expected: Vec<(String, String)>,
    }

    #[test]
    fn tagged_budget_matches_supported_findings_and_names_skips() {
        let fixture: Fixture = serde_json::from_str(include_str!(
            "../../../../contracts/structure/upstream/test/fixtures/structure/budget.json"
        ))
        .unwrap();
        let fixture_rules = fixture.rules;
        let mut rules = Rules {
            roots: fixture_rules.roots,
            max_lines: fixture_rules.max_lines,
            max_bytes: fixture_rules.max_bytes,
            shared: fixture_rules.shared,
            baseline: fixture_rules.baseline,
            grow: fixture_rules.grow,
        };
        let files = || {
            fixture
                .files
                .iter()
                .map(|file| (file.path.clone(), file.size))
        };
        let check = check_budget(&rules, &fixture.baseline, files());
        let actual: Vec<_> = check
            .findings
            .iter()
            .map(|finding| (finding.kind, finding.path.as_str()))
            .collect();
        let mut expected = Vec::new();
        for (kind, path) in &fixture.expected {
            match kind.as_str() {
                "size" | "growth" => expected.push((kind.as_str(), path.as_str())),
                skipped => assert!(check.skipped.contains(&skipped), "{skipped}"),
            }
        }
        assert_eq!(actual, expected);
        assert!(check.warnings.is_empty());
        assert_eq!(check.findings[0].next, SPLIT_MODULE);
        assert_eq!(check.findings[1].next, SPLIT_MODULE);
        assert_eq!(check.findings[2].next, TRIM_BASELINE);
        assert!(check.skipped.contains(&"cycle"));
        rules.grow = Grow::Warn;
        let check = check_budget(&rules, &fixture.baseline, files());
        assert!(check.findings.iter().all(|finding| finding.kind == "size"));
        assert_eq!(check.warnings[0].kind, "growth");
    }
}
