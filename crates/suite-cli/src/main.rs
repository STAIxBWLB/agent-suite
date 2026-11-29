mod cli;

use std::{env, path::Path, process::ExitCode};
use suite_catalog::{Result, activate, store::Store};
use suite_cli::output;

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{}", output::usage_error(&error.to_string()));
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    let executable = env::current_exe()?.canonicalize()?;
    if executable
        .file_name()
        .is_some_and(|name| name == activate::LAUNCHER)
    {
        let home = executable
            .parent()
            .and_then(Path::parent)
            .ok_or("cannot locate suite home for launcher")?;
        let mut arguments = env::args_os();
        let invoked = arguments.next().ok_or("launcher name missing")?;
        let name = Path::new(&invoked)
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or("invalid launcher name")?;
        return activate::launch(&Store::new(home), name, arguments);
    }
    cli::run(executable)
}
