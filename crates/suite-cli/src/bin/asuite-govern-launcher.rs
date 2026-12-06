use std::{env, path::Path, process::ExitCode};
use suite_shim::launch::{INSTALLED, TOOLS, run_agent};

fn main() -> ExitCode {
    match launch() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("asuite governor launcher: {error}");
            ExitCode::FAILURE
        }
    }
}

fn launch() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args_os();
    let name = args.next().ok_or("missing launcher name")?;
    let kind = Path::new(&name)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|kind| TOOLS.contains(kind))
        .ok_or("unsupported launcher name")?;
    let executable = env::current_exe()?.canonicalize()?;
    let home = executable
        .file_name()
        .filter(|name| *name == INSTALLED)
        .and_then(|_| executable.parent())
        .and_then(Path::parent)
        .ok_or("cannot locate the suite home for this launcher")?;
    Err(run_agent(home, &executable, kind, args.collect()).into())
}
