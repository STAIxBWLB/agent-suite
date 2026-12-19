mod cli;

use std::{env, path::Path, process::ExitCode, time::Instant};
use suite_catalog::{Result, activate, store::Store};
use suite_cli::output;

fn main() -> ExitCode {
    if let Some(code) = hub_relay() {
        return ExitCode::from(code);
    }
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{}", output::usage_error(&error.to_string()));
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    let govern_startup = env::var_os("ASUITE_GOVERN_PROFILE")
        .is_some_and(|value| value == "1")
        .then(Instant::now);
    let shim = shim_tool();
    let startup = (shim.is_some()
        && env::var_os("ASUITE_SHIM_PROFILE").is_some_and(|value| value == "1"))
    .then(Instant::now);
    let executable = env::current_exe()?.canonicalize()?;
    if executable
        .file_name()
        .is_some_and(|name| name == activate::LAUNCHER)
    {
        let home = executable
            .parent()
            .and_then(Path::parent)
            .ok_or("cannot locate suite home for launcher")?;
        let mut arguments = env::args_os().peekable();
        let invoked = arguments.next().ok_or("launcher name missing")?;
        let name = Path::new(&invoked)
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or("invalid launcher name")?;
        let name = if name == activate::ASUITE_ALIAS {
            "asuite"
        } else {
            name
        };
        if suite_shim::launch::TOOLS.contains(&name)
            && std::fs::read_link(home.join("bin").join(suite_shim::launch::INSTALLED))
                .is_ok_and(|target| target == Path::new("asuite"))
        {
            return Err(suite_shim::launch::run_agent(
                home,
                &executable,
                name,
                arguments.collect(),
                govern_startup,
            )
            .into());
        }
        let store = Store::new(home);
        if name == "asuite"
            && let Some(id) = shim.as_deref()
        {
            return cli::run_mcp_shim(Some(home), id, startup);
        }
        if name == "asuite"
            && (arguments
                .peek()
                .is_some_and(|argument| argument == "mcp-shim")
                || activate::pointer(&store, name, "current")?.is_none())
        {
            let home = home.to_owned();
            return cli::run(executable, Some(home));
        }
        return activate::launch(&store, name, arguments);
    }
    if let Some(id) = shim {
        return cli::run_mcp_shim(None, &id, startup);
    }
    cli::run(executable, None)
}

/// `mcp-shim ahub [--contract]`: the agent-hub relay runs before any suite
/// home or catalog lookup, so it works wherever the plugin finds `asuite`.
fn hub_relay() -> Option<u8> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let [command, tool, rest @ ..] = args.as_slice() else {
        return None;
    };
    if command != "mcp-shim" || tool != "ahub" {
        return None;
    }
    if suite_shim::hub::contract_probe(rest)? {
        println!("{}", suite_shim::hub::CONTRACT_VERSION);
        return Some(0);
    }
    Some(u8::try_from(suite_shim::hub::run()).unwrap_or(1))
}

fn shim_tool() -> Option<String> {
    let mut args = env::args_os().skip(1);
    if args.next()? != "mcp-shim" {
        return None;
    }
    let tool = args.next()?.into_string().ok()?;
    (!tool.starts_with('-') && args.next().is_none()).then_some(tool)
}
