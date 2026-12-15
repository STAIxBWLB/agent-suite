use super::{
    Context, print_report, report, resolve_targets, show_compatibility, show_inspection_warning,
    show_processes, show_registry_fallback, version_text, write_json,
};
use semver::Version;
use serde::Serialize;
use staix_cli_output::Role;
use std::time::Instant;
use suite_catalog::{
    Result, activate,
    compat::{self, Compatibility},
    process::{self, LiveProcess},
};

#[derive(Serialize)]
struct ToolState {
    id: String,
    installed: Vec<Version>,
    current: Option<Version>,
    previous: Option<Version>,
    latest: Option<Version>,
    target: Option<Version>,
    registry_fallback: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    registry_fallback_cause: Option<String>,
    pin: Option<Version>,
    held: bool,
    live_processes: Vec<LiveProcess>,
}

#[derive(Serialize)]
struct Status {
    tools: Vec<ToolState>,
    compatibility: Vec<Compatibility>,
    inspection_warning: Option<String>,
}

pub(super) fn run(context: &Context, json: bool, local: bool) -> Result<()> {
    let selected = activate::current_versions(&context.store)?;
    let compatibility = compat::evaluate(&context.store, &context.catalog, &selected)?;
    let profile = std::env::var_os("ASUITE_LIST_PROFILE").is_some_and(|v| v == "1");
    let inspection_start = profile.then(Instant::now);
    let (live, inspection_warning) = match process::inspect(&context.store) {
        Ok(live) => (live, None),
        Err(error) => (process::leases(&context.store)?, Some(error.to_string())),
    };
    let inspection_us = inspection_start.map(|start| start.elapsed().as_micros());
    let registry_start = (profile && !local).then(Instant::now);
    let targets = if local {
        None
    } else {
        let active = context
            .catalog
            .tools
            .iter()
            .filter(|tool| selected.contains_key(&tool.id));
        Some(resolve_targets(context, active))
    };
    if let Some(inspection_us) = inspection_us {
        let registry_us = registry_start.map_or(0, |start| start.elapsed().as_micros());
        eprintln!("asuite-list-profile {inspection_us} {registry_us}");
    }
    let tools = context
        .catalog
        .tools
        .iter()
        .map(|tool| {
            let id = tool.id.as_str();
            let installed = activate::installed_versions(&context.store, id)?;
            let current = selected.get(id);
            let pin = tool.pin.as_ref();
            let (target, latest, cause) = match &targets {
                // Without a lookup neither a pin nor the active version tells us what is latest.
                None => (None, None, None),
                Some(targets) => {
                    let resolved = targets.get(id).and_then(|target| target.as_ref().ok());
                    let target = resolved.map(|target| &target.version).or(pin);
                    let latest = current.into_iter().chain(target).max().cloned();
                    let cause = resolved.and_then(|target| target.fallback.as_ref());
                    (target, latest, cause)
                }
            };
            let registry_fallback = cause.is_some();
            let held = !registry_fallback
                && current
                    .zip(target)
                    .is_some_and(|(current, target)| current.cmp_precedence(target).is_gt());
            Ok(ToolState {
                id: tool.id.clone(),
                installed,
                current: current.cloned(),
                previous: activate::pointer(&context.store, id, "previous")?,
                latest,
                target: target.cloned(),
                registry_fallback,
                registry_fallback_cause: cause.cloned(),
                pin: pin.cloned(),
                held,
                live_processes: live
                    .iter()
                    .filter(|process| process.id == id)
                    .cloned()
                    .collect(),
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let status = Status {
        tools,
        compatibility,
        inspection_warning,
    };
    if json {
        return write_json(&status);
    }
    let (mut report, color) = report();
    report.section("Tools", None);
    for tool in &status.tools {
        let installed = tool
            .installed
            .iter()
            .map(Version::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        let latest = tool
            .latest
            .as_ref()
            .map_or_else(|| "unknown".into(), Version::to_string);
        let minimum = version_text(tool.pin.as_ref());
        let mut disposition = format!("min {minimum}");
        if tool.held {
            disposition.push_str(&format!(
                "  held (target {})",
                version_text(tool.target.as_ref())
            ));
        }
        report.note(
            &format!(
                "{}  installed [{}]  current {}  previous {}  latest {}  {}",
                tool.id,
                installed,
                version_text(tool.current.as_ref()),
                version_text(tool.previous.as_ref()),
                latest,
                disposition
            ),
            Some(Role::Value),
        );
        if let (Some(cause), Some(minimum)) = (&tool.registry_fallback_cause, &tool.pin) {
            show_registry_fallback(&mut report, &tool.id, minimum, cause);
        }
        show_processes(&mut report, &tool.live_processes);
    }
    show_compatibility(&mut report, &status.compatibility);
    show_inspection_warning(&mut report, status.inspection_warning.as_deref());
    print_report(&report, color)
}
