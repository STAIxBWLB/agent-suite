use std::{env, process::ExitCode};

const HELP: &str = "Usage: asuite <command>\n\nCommands:\n  help     Show help\n  version  Show the installed CLI version";

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    match args.as_slice() {
        [] => println!("{HELP}"),
        [command] if command == "help" || command == "--help" => println!("{HELP}"),
        [command] if command == "version" || command == "--version" => {
            println!("asuite {}", env!("CARGO_PKG_VERSION"));
        }
        _ => {
            eprintln!(
                "{}",
                suite_cli::output::usage_error("unknown arguments. Run asuite help for usage.")
            );
            return ExitCode::from(2);
        }
    }
    ExitCode::SUCCESS
}
