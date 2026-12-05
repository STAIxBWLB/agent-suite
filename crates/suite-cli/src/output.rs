//! asuite's terminal environment and usage-error presentation.

use staix_cli_output::{
    ErrorOptions, Styles, error_spans, paint, resolve_color, stream_env, terminal_text,
};
use std::{env, io::IsTerminal};

pub fn stream_format(is_tty: bool) -> (Option<usize>, bool, bool) {
    let read_env = |name: &str| env::var(name).ok();
    let locale = ["LC_ALL", "LC_CTYPE", "LANG"]
        .into_iter()
        .filter_map(read_env)
        .find(|value| !value.is_empty())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let ascii = !locale.contains("utf-8") && !locale.contains("utf8");
    let columns = read_env("COLUMNS")
        .and_then(|value| value.parse().ok())
        .filter(|value| *value > 0);
    let color = resolve_color(None, &stream_env(is_tty, read_env), "asuite").unwrap_or(false);
    (columns, ascii, color)
}

pub fn usage_error(what: &str) -> String {
    let tty = std::io::stderr().is_terminal();
    let (columns, ascii, color) = stream_format(tty);
    let options = ErrorOptions {
        tty,
        ascii,
        next: None,
    };
    let styles = Styles::new();
    error_spans("asuite", what, "", &options, columns)
        .and_then(|lines| {
            lines
                .iter()
                .map(|line| paint(line, color, &styles))
                .collect::<Result<Vec<_>, _>>()
        })
        .map(|lines| lines.join("\n"))
        .unwrap_or_else(|_| format!("asuite: {}", terminal_text(what, false)))
}
