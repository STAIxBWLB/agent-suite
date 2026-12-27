#[path = "cmd/adopt.rs"]
mod adopt;
#[path = "cmd/blocks.rs"]
mod blocks;
#[path = "cmd/doctor.rs"]
mod doctor;
#[path = "cmd/gc.rs"]
mod gc;
#[path = "cmd/govern.rs"]
mod govern;
mod home;
#[path = "cmd/list.rs"]
mod list;
#[path = "cmd/mcp_shim.rs"]
mod mcp_shim;
#[path = "cmd/ps.rs"]
mod ps;
#[path = "cmd/repair.rs"]
mod repair;
#[path = "cmd/secrets.rs"]
mod secrets;
#[path = "cmd/service.rs"]
mod service;
#[path = "cmd/status.rs"]
mod status;
#[path = "cmd/structure.rs"]
mod structure;
#[path = "cmd/sync.rs"]
mod sync;

use clap::{Args, CommandFactory, Parser, Subcommand};
use semver::Version;
use serde::Serialize;
use staix_cli_output::{MarkerName, Report, ReportOptions, Role};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    time::Instant,
};
use suite_catalog::{
    Result,
    activate::{self, Activation},
    alias,
    catalog::{Catalog, Kind, Tool},
    compat::{Compatibility, State},
    npm,
    process::LiveProcess,
    release,
    store::Store,
};
use suite_cli::output;

#[derive(Parser)]
#[command(
    name = "asuite",
    version,
    about = "Manage versioned agent tool installs",
    disable_help_subcommand = true
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Install and activate tools.
    Install {
        #[arg(
            value_name = "ID",
            required_unless_present = "all",
            conflicts_with = "all"
        )]
        ids: Vec<String>,
        /// Select all catalog tools except those marked include_in_all = false.
        #[arg(long)]
        all: bool,
        #[arg(long, value_name = "X.Y.Z")]
        version: Option<Version>,
        #[arg(long)]
        adopt: bool,
        #[command(flatten)]
        options: Options,
    },
    /// Update selected tools, or all active tools when no IDs are given.
    Update {
        #[arg(value_name = "ID")]
        ids: Vec<String>,
        #[command(flatten)]
        options: Options,
    },
    /// Activate the previous version of one tool.
    Rollback {
        #[arg(value_name = "ID")]
        id: String,
        #[command(flatten)]
        options: Options,
    },
    /// Show installed versions, process usage and compatibility.
    List {
        #[arg(long)]
        json: bool,
        /// Skip registry and release lookups and leave remote versions unknown.
        #[arg(long)]
        local: bool,
    },
    /// Remove inactive versions after checking running processes.
    Gc(gc::Options),
    /// Remove group and other write access from verified copies of installed versions offline.
    Repair {
        #[arg(value_name = "ID")]
        id: String,
        /// Emit machine-readable output.
        #[arg(long)]
        json: bool,
    },
    /// Preview, apply, or undo host integration.
    Sync(sync::Options),
    /// Print instruction blocks shipped by active tools.
    Blocks {
        #[arg(long)]
        json: bool,
    },
    /// Run a version-bound MCP server on stdio.
    McpShim { tool: String },
    /// Report installed versions and host alignment.
    Status {
        #[arg(long)]
        json: bool,
        /// Report pending secrets writes without locking or recovering the store.
        #[arg(long)]
        read_only: bool,
        /// Summarize current and running versions by tool. Always read-only.
        #[arg(long)]
        summary: bool,
    },
    /// List family processes by layer.
    Ps {
        #[arg(long)]
        json: bool,
    },
    /// Diagnose store and integration health.
    Doctor {
        #[arg(long)]
        json: bool,
        /// Report pending secrets writes without locking or recovering the store.
        #[arg(long)]
        read_only: bool,
    },
    /// Store run-time credentials and pass them to commands.
    Secrets {
        #[command(subcommand)]
        command: secrets::Command,
    },
    /// Check the project structure budget.
    Structure {
        #[command(subcommand)]
        command: structure::Command,
    },
    /// Keep declared services running under the user service manager.
    Service {
        #[command(subcommand)]
        command: service::Command,
    },
    /// Copy legacy dotfiles versions and repoint their PATH links.
    Adopt {
        #[arg(long)]
        apply: bool,
        #[arg(long)]
        json: bool,
    },
    /// Inspect observed usage and quota.
    Govern {
        #[command(subcommand)]
        command: govern::Command,
    },
    /// Show command usage.
    Help,
    /// Print the installed CLI version.
    Version,
}

#[derive(Args, Clone, Copy)]
struct Options {
    /// Show the changes without installing or activating tools.
    #[arg(long)]
    dry_run: bool,
    /// Emit machine-readable output.
    #[arg(long)]
    json: bool,
}

struct Context {
    executable: PathBuf,
    user_bin: PathBuf,
    store: Store,
    catalog: Catalog,
}

pub fn run_mcp_shim(
    launcher_home: Option<&Path>,
    tool: &str,
    startup: Option<Instant>,
) -> Result<()> {
    let home = match launcher_home {
        Some(home) => home.to_owned(),
        None => {
            let home = PathBuf::from(env::var_os("HOME").ok_or("HOME is not set")?);
            let variables = ["AGENT_SUITE_HOME", "AGENTHUB_HOME"]
                .into_iter()
                .filter_map(|name| env::var(name).ok().map(|value| (name.to_owned(), value)))
                .collect();
            home::resolve_suite_home(&home, &variables)?
        }
    };
    let home_ready = startup.map(|_| Instant::now());
    let catalog = Catalog::load(&home)?;
    let profile = startup
        .zip(home_ready)
        .map(|(startup, home_ready)| mcp_shim::StartupProfile {
            home_us: (home_ready - startup).as_micros(),
            catalog_us: home_ready.elapsed().as_micros(),
        });
    mcp_shim::run(&Store::new(home), &catalog, tool, profile)
}

pub fn run(executable: PathBuf, launcher_home: Option<PathBuf>) -> Result<()> {
    let cli = Cli::parse();
    let command = match cli.command {
        None | Some(Command::Help) => {
            Cli::command().print_help()?;
            println!();
            return Ok(());
        }
        Some(Command::Version) => {
            println!("asuite {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some(Command::Structure { command }) => return structure::run(command),
        Some(command) => command,
    };
    // The service unit carries the suite home as text: refuse an override it
    // cannot carry before resolution silently falls back to another home.
    if matches!(
        command,
        Command::Service {
            command: service::Command::Enable(_) | service::Command::Status { .. }
        }
    ) && env::var_os("AGENT_SUITE_HOME").is_some_and(|value| value.to_str().is_none())
    {
        return Err(
            "AGENT_SUITE_HOME is not valid UTF-8, so the unit cannot carry it; fix it, then retry"
                .into(),
        );
    }

    let home = PathBuf::from(
        env::var_os("HOME")
            .ok_or("HOME is not set. Set HOME to your absolute home directory and retry.")?,
    );
    if matches!(&command, Command::Gc(_) | Command::Repair { .. }) {
        if home.to_str().is_none() || !home.is_absolute() || !home.is_dir() {
            return Err("HOME must be an existing absolute UTF-8 directory. Set HOME to your home directory and retry.".into());
        }
        if env::var_os("AGENTHUB_HOME").is_some_and(|value| value.to_str().is_none()) {
            return Err(
                "AGENTHUB_HOME is not valid UTF-8. Set it to an absolute UTF-8 path and retry."
                    .into(),
            );
        }
        sync::hub_home(&home, &sync::environment())?;
    }
    let user_bin = absolute(home.join(".local/bin"))?;
    let home = if let Some(home) = launcher_home {
        home
    } else {
        home::resolve_suite_home(&home, &sync::environment())?
    };
    let catalog = Catalog::load(&home)?;
    let context = Context {
        executable,
        user_bin,
        store: Store::new(home),
        catalog,
    };

    match command {
        Command::Install {
            ids,
            all,
            version,
            adopt,
            options,
        } => {
            let selected = if all {
                context
                    .catalog
                    .tools
                    .iter()
                    .filter(|tool| tool.include_in_all)
                    .map(|tool| tool.id.to_owned())
                    .collect()
            } else {
                ids
            };
            install(&context, selected, version.as_ref(), adopt, false, options)
        }
        Command::Update { ids, options } => {
            let selected = if ids.is_empty() {
                activate::current_versions(&context.store)?
                    .into_keys()
                    .collect()
            } else {
                ids
            };
            install(&context, selected, None, false, true, options)
        }
        Command::Rollback { id, options } => rollback(&context, &id, options),
        Command::List { json, local } => list::run(&context, json, local),
        Command::Gc(options) => gc::run(&context, options),
        Command::Repair { id, json } => repair::run(&context, &id, json),
        Command::Sync(options) => sync::run(&context, options),
        Command::Blocks { json } => blocks::run(&context, json),
        Command::McpShim { tool } => mcp_shim::run(&context.store, &context.catalog, &tool, None),
        Command::Status {
            json,
            read_only,
            summary,
        } => status::run(&context, json, read_only, summary),
        Command::Ps { json } => ps::run(&context, json),
        Command::Doctor { json, read_only } => doctor::run(&context, json, read_only),
        Command::Secrets { command } => secrets::run(context.store.home(), command),
        Command::Service { command } => service::run(&context, command),
        Command::Adopt { apply, json } => adopt::run(&context, apply, json),
        Command::Govern { command } => govern::run(context.store.home(), command),
        Command::Help | Command::Version | Command::Structure { .. } => {
            unreachable!("handled before loading the store")
        }
    }
}

fn absolute(path: PathBuf) -> io::Result<PathBuf> {
    if path.is_absolute() {
        Ok(path)
    } else {
        Ok(env::current_dir()?.join(path))
    }
}

fn registry(context: &Context) -> &str {
    context
        .catalog
        .registry
        .as_deref()
        .unwrap_or(npm::DEFAULT_REGISTRY)
}

fn latest(context: &Context, tool: &Tool) -> Result<Version> {
    match tool.kind {
        Kind::Npm => npm::latest(registry(context), &tool.source),
        Kind::Release => release::latest(&tool.source),
    }
}

struct TargetVersion {
    version: Version,
    fallback: Option<String>,
}

fn resolve_target(context: &Context, tool: &Tool) -> Result<TargetVersion> {
    let (version, fallback) = match latest(context, tool) {
        Ok(latest) => (
            tool.pin
                .as_ref()
                .filter(|minimum| latest.cmp_precedence(minimum).is_lt())
                .cloned()
                .unwrap_or(latest),
            None,
        ),
        Err(error) => {
            let Some(minimum) = tool.pin.clone() else {
                return Err(format!("{}: registry lookup failed: {error}", tool.id).into());
            };
            (minimum, Some(error.to_string()))
        }
    };
    Ok(TargetVersion { version, fallback })
}

fn resolve_targets<'a>(
    context: &Context,
    tools: impl Iterator<Item = &'a Tool>,
) -> BTreeMap<&'a str, Result<TargetVersion>> {
    std::thread::scope(|scope| {
        let lookups: Vec<_> = tools
            .map(|tool| {
                (
                    tool.id.as_str(),
                    scope.spawn(move || resolve_target(context, tool)),
                )
            })
            .collect();
        lookups
            .into_iter()
            .map(|(id, lookup)| {
                (
                    id,
                    lookup.join().unwrap_or_else(|_| {
                        Err(format!("latest version lookup failed for {id}").into())
                    }),
                )
            })
            .collect()
    })
}

#[derive(Serialize)]
struct Hold {
    id: String,
    current: Version,
    pin: Option<Version>,
    candidate: Version,
}

#[derive(Serialize)]
struct RegistryFallback {
    minimum: Version,
    cause: String,
}

#[derive(Default)]
struct TargetNotes {
    held: Vec<Hold>,
    registry_fallbacks: BTreeMap<String, RegistryFallback>,
}

impl TargetNotes {
    fn reportable_holds(&self) -> Vec<&Hold> {
        // Still keep the active version after a failed lookup, but report
        // the fallback instead of claiming the registry is behind current.
        self.held
            .iter()
            .filter(|hold| !self.registry_fallbacks.contains_key(&hold.id))
            .collect()
    }
}

fn check_adopt_paths(context: &Context, tool: &Tool) -> Result<()> {
    let suite_bin = context.store.home().join("bin");
    let shared = alias::same_dir(&context.user_bin, &suite_bin);
    for binary in &tool.binaries {
        let path = context.user_bin.join(binary);
        // Through a shared bin the managed alias script is the stable entry,
        // which a catalog tool that lists `ast` takes over.
        if path != suite_bin.join(binary) && !(shared && alias::is_script(&path)) {
            activate::check_adopt_link(&path)?;
        }
    }
    Ok(())
}

fn install(
    context: &Context,
    ids: Vec<String>,
    version: Option<&Version>,
    adopt: bool,
    update: bool,
    options: Options,
) -> Result<()> {
    let mut refused = Vec::new();
    let result = install_selected(context, ids, version, adopt, update, options, &mut refused);
    if refused.is_empty() {
        return result;
    }
    if let Err(error) = result {
        refused.push(error.to_string());
    }
    Err(refused.join("\n").into())
}

fn install_selected(
    context: &Context,
    ids: Vec<String>,
    version: Option<&Version>,
    adopt: bool,
    update: bool,
    options: Options,
    refused: &mut Vec<String>,
) -> Result<()> {
    let mut tools = ids
        .into_iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|id| {
            context
                .catalog
                .get(&id)
                .ok_or_else(|| format!("unknown tool {id}").into())
        })
        .collect::<Result<Vec<_>>>()?;
    if adopt {
        tools.retain(|tool| match check_adopt_paths(context, tool) {
            Ok(()) => true,
            Err(error) => {
                refused.push(format!("{}: {error}", tool.id));
                false
            }
        });
        if tools.is_empty() && !options.dry_run && !refused.is_empty() {
            return Ok(());
        }
    }
    let mut targets = if version.is_none() {
        resolve_targets(context, tools.iter().copied())
    } else {
        BTreeMap::new()
    };
    let mut selection = BTreeMap::new();
    let mut notes = TargetNotes::default();
    for tool in tools {
        let id = &tool.id;
        let mut candidate = if let Some(version) = version {
            version.clone()
        } else {
            let target = targets
                .remove(id.as_str())
                .expect("selected tool has a target")?;
            if let Some(cause) = target.fallback {
                notes.registry_fallbacks.insert(
                    id.clone(),
                    RegistryFallback {
                        minimum: target.version.clone(),
                        cause,
                    },
                );
            }
            target.version
        };
        if version.is_none()
            && adopt
            && let Some(adopted) = tool
                .binaries
                .iter()
                .filter_map(|bin| activate::adopted_version(&context.user_bin.join(bin), id))
                .max()
        {
            candidate = candidate.max(adopted);
        }
        selection.insert(id.clone(), candidate);
    }
    if version.is_none() {
        check_candidates(
            context,
            &mut selection,
            &mut notes.held,
            update && options.dry_run,
        )?;
    }
    if options.dry_run {
        return show_plan(&selection, &notes, adopt, options);
    }
    if selection.is_empty() && !adopt {
        return show_no_activation(&notes, options.json);
    }
    let candidates = selection.clone();
    let prepared = candidates
        .iter()
        .map(|(id, version)| {
            let tool = context
                .catalog
                .get(id)
                .expect("selection only contains catalog tools");
            match tool.kind {
                Kind::Npm => npm::prepare(&context.store, tool, version, registry(context)),
                Kind::Release => release::prepare(&context.store, tool, version),
            }
            .map(|prepared| (id.clone(), prepared))
        })
        .collect::<Result<Vec<_>>>()?;
    let locked = context.store.lock()?;
    if version.is_none() {
        check_candidates(context, &mut selection, &mut notes.held, false)?;
    }
    if adopt {
        for hold in &mut notes.held {
            // Resolve the pointer again under the lock before provisioning links.
            let current = activate::pointer(&context.store, &hold.id, "current")?
                .filter(|current| current.cmp_precedence(&hold.candidate).is_gt())
                .ok_or_else(|| {
                    format!(
                        "{} active version changed during adoption. Rerun the install command.",
                        hold.id
                    )
                })?;
            hold.current = current.clone();
            selection.insert(hold.id.clone(), current);
        }
    }
    if adopt {
        selection.retain(|id, _| {
            let tool = context
                .catalog
                .get(id)
                .expect("selection only contains catalog tools");
            match check_adopt_paths(context, tool) {
                Ok(()) => true,
                Err(error) => {
                    refused.push(format!("{id}: {error}"));
                    false
                }
            }
        });
        notes.held.retain(|hold| selection.contains_key(&hold.id));
    }
    if selection.is_empty() {
        return show_no_activation(&notes, options.json);
    }
    for (id, install) in prepared {
        if selection.get(&id) == candidates.get(&id) {
            locked.promote(install)?;
        }
    }
    let mut result = activate::activate(
        &locked,
        &context.catalog,
        &selection,
        &context.executable,
        &context.user_bin,
        adopt,
    )?;
    if adopt {
        for hold in &notes.held {
            selection.remove(&hold.id);
        }
        result
            .changes
            .retain(|change| selection.contains_key(&change.id));
    }
    let console_warnings = sync::refresh_console(context, &selection);
    drop(locked);
    mcp_shim::capture(context, &selection);
    show_activation(&result, &console_warnings, &notes, adopt, options.json)
}

fn check_candidates(
    context: &Context,
    selection: &mut BTreeMap<String, Version>,
    held: &mut Vec<Hold>,
    omit_unchanged: bool,
) -> Result<()> {
    for (id, current) in activate::current_versions(&context.store)? {
        let Some(candidate) = selection.get(&id) else {
            continue;
        };
        if current.cmp_precedence(candidate).is_gt() {
            let candidate = selection.remove(&id).expect("candidate exists");
            let pin = context.catalog.get(&id).and_then(|tool| tool.pin.clone());
            held.push(Hold {
                id,
                current,
                pin,
                candidate,
            });
        } else if omit_unchanged && current == *candidate {
            selection.remove(&id);
        }
    }
    Ok(())
}

fn rollback(context: &Context, id: &str, options: Options) -> Result<()> {
    if context.catalog.get(id).is_none() {
        return Err(format!("unknown tool {id}").into());
    }
    let selected = || -> Result<BTreeMap<String, Version>> {
        let version = activate::pointer(&context.store, id, "previous")?
            .ok_or_else(|| format!("{id} has no previous version"))?;
        Ok(BTreeMap::from([(id.to_owned(), version)]))
    };
    if options.dry_run {
        return show_plan(&selected()?, &TargetNotes::default(), false, options);
    }
    let locked = context.store.lock()?;
    let candidates = selected()?;
    let result = activate::activate(
        &locked,
        &context.catalog,
        &candidates,
        &context.executable,
        &context.user_bin,
        false,
    )?;
    show_activation(
        &result,
        &sync::refresh_console(context, &candidates),
        &TargetNotes::default(),
        false,
        options.json,
    )
}

fn version_text(version: Option<&Version>) -> String {
    version.map_or_else(|| "-".into(), Version::to_string)
}

fn show_no_activation(notes: &TargetNotes, json: bool) -> Result<()> {
    show_activation(
        &Activation {
            changes: Vec::new(),
            compatibility: Vec::new(),
            live_older: Vec::new(),
            preserved_links: Vec::new(),
            repointed_links: Vec::new(),
            inspection_warning: None,
        },
        &[],
        notes,
        false,
        json,
    )
}

fn show_plan(
    selection: &BTreeMap<String, Version>,
    notes: &TargetNotes,
    adopt: bool,
    options: Options,
) -> Result<()> {
    let held = notes.reportable_holds();
    if options.json {
        #[derive(Serialize)]
        struct Plan<'a> {
            dry_run: bool,
            activate: &'a BTreeMap<String, Version>,
            held: &'a [&'a Hold],
            #[serde(skip_serializing_if = "BTreeMap::is_empty")]
            registry_fallbacks: &'a BTreeMap<String, RegistryFallback>,
        }
        return write_json(&Plan {
            dry_run: options.dry_run,
            activate: selection,
            held: &held,
            registry_fallbacks: &notes.registry_fallbacks,
        });
    }
    let (mut report, color) = report();
    if selection.is_empty() {
        report.line("No activation changes.")?;
    } else {
        report.section("Planned activation", None);
        for (id, version) in selection {
            report.note(&format!("{id} {version}"), Some(Role::Value));
        }
    }
    show_holds(&mut report, &held, adopt, true);
    for (id, fallback) in &notes.registry_fallbacks {
        show_registry_fallback(&mut report, id, &fallback.minimum, &fallback.cause);
    }
    print_report(&report, color)
}

fn show_activation(
    result: &Activation,
    console_warnings: &[String],
    notes: &TargetNotes,
    adopt: bool,
    json: bool,
) -> Result<()> {
    let held = notes.reportable_holds();
    if json {
        #[derive(Serialize)]
        struct ActivationOutput<'a> {
            #[serde(flatten)]
            activation: &'a Activation,
            #[serde(skip_serializing_if = "Option::is_none")]
            alean_takeover: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            achan_takeover: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            ajob_takeover: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            abot_takeover: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            atask_takeover: Option<String>,
            console_warnings: &'a [String],
            held: &'a [&'a Hold],
            #[serde(skip_serializing_if = "BTreeMap::is_empty")]
            registry_fallbacks: &'a BTreeMap<String, RegistryFallback>,
        }
        return write_json(&ActivationOutput {
            activation: result,
            alean_takeover: adopt::takeover(result, "alean"),
            achan_takeover: adopt::takeover(result, "achan"),
            ajob_takeover: adopt::takeover(result, "ajob"),
            abot_takeover: adopt::takeover(result, "abot"),
            atask_takeover: adopt::takeover(result, "atask"),
            console_warnings,
            held: &held,
            registry_fallbacks: &notes.registry_fallbacks,
        });
    }
    let (mut report, color) = report();
    add_activation_report(&mut report, result, console_warnings)?;
    show_holds(&mut report, &held, adopt, false);
    for (id, fallback) in &notes.registry_fallbacks {
        show_registry_fallback(&mut report, id, &fallback.minimum, &fallback.cause);
    }
    print_report(&report, color)
}

fn add_activation_report(
    report: &mut Report,
    result: &Activation,
    console_warnings: &[String],
) -> Result<()> {
    if result.changes.is_empty() {
        report.line("No activation changes.")?;
    } else {
        report.section("Active versions", None);
    }
    for change in &result.changes {
        report.note(
            &format!(
                "{} {} (previous {})",
                change.id,
                change.current,
                version_text(change.previous.as_ref())
            ),
            Some(Role::Value),
        );
    }
    if !result.live_older.is_empty() {
        report.section("Processes on older versions", None);
        show_processes(report, &result.live_older);
    }
    for path in &result.repointed_links {
        report.bullet(
            MarkerName::Ok,
            &format!(
                "repointed {} from the dotfiles copy to the suite launcher",
                path.display()
            ),
            false,
        );
    }
    for path in &result.preserved_links {
        report.bullet(
            MarkerName::Warn,
            &format!("kept existing {}", path.display()),
            false,
        );
    }
    for id in ["alean", "achan", "ajob", "abot", "atask"] {
        if let Some(command) = adopt::takeover(result, id) {
            report.note(
                &format!("To replace the existing {id} PATH symlink, run"),
                Some(Role::Hint),
            );
            report.line(&command)?;
        }
    }
    show_compatibility(report, &result.compatibility);
    for warning in console_warnings {
        report.bullet(MarkerName::Warn, warning, false);
    }
    show_inspection_warning(report, result.inspection_warning.as_deref());
    Ok(())
}

fn show_holds(report: &mut Report, held: &[&Hold], adopt: bool, dry_run: bool) {
    for hold in held {
        report.note(
            &format!(
                "{} held at {}: target {} would downgrade",
                hold.id, hold.current, hold.candidate
            ),
            Some(Role::Value),
        );
        if adopt && dry_run {
            report.next(&format!(
                "asuite install {} --adopt --version {}",
                hold.id, hold.current
            ));
        } else if !adopt {
            report.next(&format!(
                "asuite install {} --version {}",
                hold.id, hold.candidate
            ));
        }
    }
}

fn show_registry_fallback(report: &mut Report, id: &str, minimum: &Version, cause: &str) {
    report.note(
        &format!("{id}: registry lookup failed ({cause}); using catalog minimum {minimum}"),
        Some(Role::Hint),
    );
}

fn show_inspection_warning(report: &mut Report, warning: Option<&str>) {
    if let Some(warning) = warning {
        report.bullet(
            MarkerName::Warn,
            &format!("Process inspection incomplete: {warning}"),
            false,
        );
    }
}

fn show_processes(report: &mut Report, processes: &[LiveProcess]) {
    for process in processes {
        report.note(
            &format!("{} {} PID {}", process.id, process.version, process.pid),
            Some(Role::Hint),
        );
    }
}

fn show_compatibility(report: &mut Report, entries: &[Compatibility]) {
    if entries.is_empty() {
        return;
    }
    report.section("Compatibility", None);
    for rule in entries {
        let (marker, label) = match rule.state {
            State::Compatible => (MarkerName::Ok, "compatible"),
            State::Incompatible => (MarkerName::Fail, "incompatible"),
            State::Unknown => (MarkerName::Unknown, "unknown"),
        };
        report.bullet(marker, &format!("{label}: {}", rule.detail), false);
    }
}

pub(crate) fn write_json(value: &impl Serialize) -> Result<()> {
    let mut output = io::stdout().lock();
    serde_json::to_writer(&mut output, value)?;
    writeln!(output)?;
    Ok(())
}

pub(crate) fn report() -> (Report, bool) {
    let (width, ascii, color) = output::stream_format(io::stdout().is_terminal());
    (Report::new(width, ascii, ReportOptions::default()), color)
}

pub(crate) fn print_report(report: &Report, color: bool) -> Result<()> {
    let mut output = io::stdout().lock();
    for line in report.render(color)? {
        writeln!(output, "{line}")?;
    }
    Ok(())
}
