use crate::{
    Result,
    hosts::{HomeOverride, OverrideRule, Scope, TABLE},
};
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    path::{Component, Path, PathBuf},
};

pub type Environment = BTreeMap<String, String>;

pub struct HostEnvironment<'a> {
    pub home: &'a Path,
    pub variables: &'a Environment,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Refusal {
    pub host: String,
    pub code: &'static str,
    pub variable: String,
    pub file: Option<PathBuf>,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Redirect {
    pub target: String,
    pub from: PathBuf,
    pub to: PathBuf,
    pub reason: &'static str,
}

#[derive(Clone, Debug, Default)]
pub struct Roots {
    pub current: Vec<PathBuf>,
    pub legacy: Vec<PathBuf>,
}

#[derive(Clone, Debug, Default)]
pub struct HostPaths {
    pub paths: BTreeMap<String, Vec<PathBuf>>,
    pub legacy_paths: BTreeMap<String, Vec<PathBuf>>,
    pub roots: BTreeMap<String, Roots>,
    pub refusals: Vec<Refusal>,
    pub redirects: Vec<Redirect>,
    pub suite_receipts: Option<PathBuf>,
    pub suite_receipt_refusal: Option<Refusal>,
}

#[derive(Debug, Default)]
pub struct SkillRoots {
    pub roots: BTreeMap<String, Vec<PathBuf>>,
    pub refusals: Vec<Refusal>,
    pub redirects: Vec<Redirect>,
}

pub struct ResolveOptions<'a> {
    pub workspace: Option<&'a Path>,
    pub hosts: &'a [&'a str],
    pub scopes: &'a [Scope],
    pub redirect_managed_profiles: bool,
}

impl HostEnvironment<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        self.variables.get(key).map(String::as_str)
    }

    fn trimmed(&self, key: &str) -> Option<&str> {
        self.get(key)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    }

    fn orca_home(&self, variable: &str) -> PathBuf {
        self.trimmed(variable).map_or_else(
            || self.home.join("Library/Application Support/orca"),
            PathBuf::from,
        )
    }
}

impl Default for ResolveOptions<'_> {
    fn default() -> Self {
        Self {
            workspace: None,
            hosts: &[],
            scopes: &[Scope::User],
            redirect_managed_profiles: true,
        }
    }
}

pub fn resolve_host_paths(
    environment: &HostEnvironment<'_>,
    options: &ResolveOptions<'_>,
) -> Result<HostPaths> {
    let mut result = HostPaths::default();
    for id in selected(options.hosts, TABLE.hosts.keys().map(String::as_str)) {
        let host = TABLE
            .hosts
            .get(id)
            .ok_or_else(|| format!("unknown host {id}"))?;
        let start = result.refusals.len();
        let mut current = Vec::new();
        let mut legacy = Vec::new();
        let mut roots = Roots::default();
        for file in &host.files {
            if !options.scopes.contains(&file.scope) {
                continue;
            }
            let base = match file.scope {
                Scope::User => environment.home,
                Scope::Project => match options.workspace {
                    Some(path) => path,
                    None => continue,
                },
            };
            let root = match &file.home_override {
                None => base.to_owned(),
                Some(overrides) => match config_root(id, overrides, environment, base) {
                    Ok(root) => root,
                    Err(refusal) => {
                        result.refusals.push(refusal);
                        continue;
                    }
                },
            };
            let from = normalize(&root.join(&file.path));
            for variable in &file.route_variables {
                if environment.trimmed(variable).is_some() {
                    result.refusals.push(Refusal {
                        host: id.into(), code: "opencode-config-route", variable: variable.clone(), file: Some(from.clone()),
                        reason: format!("{variable} routes OpenCode away from {}; unset it and resolve paths again before applying", from.display()),
                    });
                }
            }
            let sibling = match (&file.default_sibling_root, &file.home_override) {
                (Some(sibling), Some(rule)) if environment.trimmed(&rule.key).is_none() => {
                    base.join(sibling)
                }
                _ => parent(&from),
            };
            legacy.push(from.clone());
            roots.legacy.push(sibling.clone());
            if options.redirect_managed_profiles
                && let Some(personal) = &file.personal_source
            {
                let to = environment
                    .home
                    .join(
                        file.home_override
                            .as_ref()
                            .map_or("", |rule| rule.directory.as_str()),
                    )
                    .join(&file.path);
                if from != to
                    && managed_profile(
                        &root,
                        &personal.profile,
                        &environment.orca_home(&personal.orca_home_variable),
                    )?
                {
                    result.redirects.push(Redirect {
                        target: id.into(),
                        from,
                        to: to.clone(),
                        reason: "Orca re-syncs this managed file from the personal source",
                    });
                    roots.current.push(
                        file.default_sibling_root
                            .as_ref()
                            .map_or_else(|| parent(&to), |sibling| environment.home.join(sibling)),
                    );
                    current.push(to);
                    continue;
                }
            }
            current.push(from);
            roots.current.push(sibling);
        }
        if !current.is_empty() || result.refusals.len() == start {
            result.paths.insert(id.into(), current);
            result.legacy_paths.insert(id.into(), legacy);
            result.roots.insert(id.into(), roots);
        }
    }
    match resolve_suite_home(environment)? {
        Ok(home) => result.suite_receipts = Some(home.join("receipts")),
        Err(refusal) => result.suite_receipt_refusal = Some(refusal),
    }
    Ok(result)
}

pub fn resolve_suite_home(
    environment: &HostEnvironment<'_>,
) -> Result<std::result::Result<PathBuf, Refusal>> {
    let suite = environment.trimmed("AGENT_SUITE_HOME");
    let hub = environment.trimmed("AGENTHUB_HOME");
    if let Some(setting) = suite.or(hub)
        && !Path::new(setting).is_absolute()
    {
        return Ok(Err(relative_refusal(
            "",
            if suite.is_some() {
                "AGENT_SUITE_HOME"
            } else {
                "AGENTHUB_HOME"
            },
        )));
    }
    let root = suite.map_or_else(
        || {
            hub.map_or_else(|| environment.home.join(".agenthub"), PathBuf::from)
                .join("suite")
        },
        PathBuf::from,
    );
    Ok(Ok(canonical(&root)?))
}

pub fn resolve_skill_roots(
    environment: &HostEnvironment<'_>,
    options: &ResolveOptions<'_>,
) -> Result<SkillRoots> {
    let home = canonical(environment.home)?;
    let workspace = options
        .workspace
        .filter(|path| !path.as_os_str().is_empty());
    let mut result = SkillRoots::default();
    for id in selected(options.hosts, TABLE.skills.keys().map(String::as_str)) {
        let Some(host) = TABLE.skills.get(id) else {
            continue;
        };
        let project = options
            .scopes
            .contains(&Scope::Project)
            .then_some(host.project.as_deref())
            .flatten();
        if project.is_some() && workspace.is_none() {
            result.refusals.push(Refusal {
                host: id.into(),
                code: "invalid-target",
                variable: String::new(),
                file: None,
                reason: format!("{id}: supply a workspace root to resolve the project skill root"),
            });
            continue;
        }

        let mut roots = Vec::new();
        if options.scopes.contains(&Scope::User) {
            let preferred = host.preferred_override.as_ref().filter(|rule| {
                environment
                    .get(&rule.key)
                    .is_some_and(|value| !value.is_empty())
            });
            let rule = preferred.or(host.home_override.as_ref());
            let root = if let Some(rule) = rule {
                if environment
                    .get(&rule.key)
                    .is_some_and(|value| value.contains(char::from(0)))
                {
                    result.refusals.push(Refusal {
                        host: id.into(), code: "invalid-skill-override", variable: rule.key.clone(), file: None,
                        reason: format!("{} contains a NUL character; supply an absolute directory or unset the override", rule.key),
                    });
                    continue;
                }
                match config_root(id, rule, environment, &home) {
                    Ok(root) => root,
                    Err(refusal) => {
                        result.refusals.push(refusal);
                        continue;
                    }
                }
            } else {
                home.clone()
            };
            let from = root.join(if preferred.is_some() {
                "skills"
            } else {
                &host.path
            });
            let personal = host.home_override.as_ref().map_or_else(
                || home.join(&host.path),
                |rule| home.join(&rule.directory).join(&host.path),
            );
            if options.redirect_managed_profiles
                && from != personal
                && let Some(profile) = host.managed_profile.as_deref()
                && managed_profile(
                    &root,
                    profile,
                    &environment.orca_home("ORCA_USER_DATA_PATH"),
                )?
            {
                result.redirects.push(Redirect {
                    target: id.into(),
                    from,
                    to: personal.clone(),
                    reason: "The managed profile uses the personal skill root",
                });
                roots.push(personal);
            } else {
                roots.push(from);
            }
        }
        if let Some((project, workspace)) = project.zip(workspace) {
            roots.push(normalize(&workspace.join(project)));
        }
        result.roots.insert(id.into(), roots);
    }
    Ok(result)
}

fn parent(path: &Path) -> PathBuf {
    path.parent().unwrap_or(path).to_owned()
}

fn selected<'a>(requested: &'a [&'a str], fallback: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    if requested.is_empty() {
        return fallback.collect();
    }
    let mut seen = BTreeSet::new();
    requested
        .iter()
        .copied()
        .filter(|id| seen.insert(*id))
        .collect()
}

fn relative_refusal(host: &str, variable: &str) -> Refusal {
    Refusal {
        host: host.into(),
        code: "relative-override",
        variable: variable.into(),
        file: None,
        reason: format!("{variable} is relative; unset it or supply an absolute directory"),
    }
}

fn config_root(
    id: &str,
    rule: &HomeOverride,
    environment: &HostEnvironment<'_>,
    home: &Path,
) -> std::result::Result<PathBuf, Refusal> {
    let key = rule.key.as_str();
    let raw = match rule.rule {
        OverrideRule::TrimPresence => environment.get(key).map(str::trim),
        _ => environment.get(key),
    };
    let Some(setting) = raw else {
        return Ok(home.join(&rule.directory));
    };
    if setting.is_empty() {
        return match rule.rule {
            OverrideRule::EmptyMeansSet => Err(Refusal {
                host: id.into(),
                code: "empty-override",
                variable: key.into(),
                file: None,
                reason: format!("{key} is set but empty; unset it or supply an absolute directory"),
            }),
            _ => Ok(home.join(&rule.directory)),
        };
    }
    let expanded = match rule.rule {
        OverrideRule::ExpandTilde if setting == "~" => home.to_owned(),
        OverrideRule::ExpandTilde if setting.starts_with("~/") || setting.starts_with("~\\") => {
            let mut path = home.to_owned();
            path.extend(
                setting[2..]
                    .split(['/', '\\'])
                    .filter(|part| !part.is_empty()),
            );
            path
        }
        _ => PathBuf::from(setting),
    };
    if !expanded.is_absolute() {
        return Err(relative_refusal(id, key));
    }
    let given = normalize(&expanded);
    if matches!(rule.rule, OverrideRule::AbsoluteOnly) {
        return Ok(given);
    }
    let current_home = environment
        .trimmed("HOME")
        .map_or_else(|| home.to_owned(), |value| normalize(Path::new(value)));
    if let Ok(within) = given.strip_prefix(current_home) {
        return Ok(home.join(within));
    }
    Ok(given)
}

fn normalize(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir if result.as_os_str().is_empty() || result.ends_with("..") => {
                result.push("..");
            }
            Component::ParentDir => {
                result.pop();
            }
            component => result.push(component),
        }
    }
    result
}

pub(crate) fn canonical(path: &Path) -> Result<PathBuf> {
    let path = normalize(&if path.is_absolute() {
        path.to_owned()
    } else {
        env::current_dir()?.join(path)
    });
    match fs::canonicalize(&path) {
        Ok(path) => Ok(path),
        Err(error) => match (path.parent(), path.file_name()) {
            (Some(parent), Some(name)) => Ok(canonical(parent)?.join(name)),
            _ => Err(error.into()),
        },
    }
}

fn managed_profile(root: &Path, profile: &str, orca: &Path) -> Result<bool> {
    let root = canonical(root)?;
    let orca = canonical(orca)?;
    let Ok(relative) = root.strip_prefix(orca) else {
        return Ok(false);
    };
    let parts = relative
        .iter()
        .map(|part| part.to_str().unwrap_or_default())
        .collect::<Vec<_>>();
    Ok(match (profile, parts.as_slice()) {
        ("claude", ["claude-profiles", account, "home"])
        | ("codex", ["codex-accounts", account, "home"]) => !account.is_empty(),
        ("codex", ["codex-runtime-home", "home"]) => true,
        _ => false,
    })
}
