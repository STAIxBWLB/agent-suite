//! asuite's terminal environment and usage-error presentation.

use staix_cli_output::{
    ErrorOptions, Styles, error_spans, paint, resolve_color, stream_env, terminal_text,
};
use std::{env, io::IsTerminal};

pub fn stream_format(is_tty: bool) -> (Option<usize>, bool, bool) {
    stream_format_from(is_tty, |name| env::var(name).ok())
}

fn stream_format_from(
    is_tty: bool,
    read_env: impl Fn(&str) -> Option<String>,
) -> (Option<usize>, bool, bool) {
    let locale = ["LC_ALL", "LC_CTYPE", "LANG"]
        .into_iter()
        .filter_map(&read_env)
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
    format_usage_error(what, tty, columns, ascii, color)
}

fn format_usage_error(
    what: &str,
    tty: bool,
    columns: Option<usize>,
    ascii: bool,
    color: bool,
) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;
    use staix_cli_output::{WrapOptions, cell_width, wrap};

    #[test]
    fn stream_format_preserves_locale_columns_and_color_precedence() {
        let format = |tty, env: &[(&str, &str)]| {
            stream_format_from(tty, |key| {
                env.iter()
                    .find(|(name, _)| *name == key)
                    .map(|(_, value)| (*value).into())
            })
        };
        assert_eq!(format(false, &[]), (None, true, false));
        assert_eq!(
            format(
                false,
                &[
                    ("LC_ALL", "C"),
                    ("LANG", "C.UTF-8"),
                    ("COLUMNS", "36"),
                    ("FORCE_COLOR", "1")
                ]
            ),
            (Some(36), true, true)
        );
        assert_eq!(
            format(
                true,
                &[
                    ("LC_ALL", ""),
                    ("LC_CTYPE", "ko_KR.UTF-8"),
                    ("COLUMNS", "0"),
                    ("NO_COLOR", "1"),
                    ("FORCE_COLOR", "1")
                ]
            ),
            (None, false, false)
        );
        assert_eq!(
            format(
                true,
                &[
                    ("LANG", "ko_KR.utf8"),
                    ("COLUMNS", "bad"),
                    ("FORCE_COLOR", "0")
                ]
            ),
            (None, false, false)
        );
    }

    #[test]
    fn usage_error_keeps_the_pipe_line_and_terminal_marker() {
        assert_eq!(
            format_usage_error("unknown tool", false, None, true, false),
            "asuite: unknown tool"
        );
        assert_eq!(
            format_usage_error("unknown tool", true, None, true, false),
            "x asuite: unknown tool"
        );
    }

    #[test]
    fn shared_width_and_wrap_follow_the_tagged_unicode_fixtures() {
        assert_eq!(cell_width("لا"), 2);
        assert_eq!(
            wrap(
                "क्षक्ष",
                Some(1),
                WrapOptions {
                    hang: 0,
                    ..WrapOptions::default()
                }
            )
            .unwrap(),
            ["क्ष", "क्ष"]
        );
    }

    #[test]
    fn shared_wrap_applies_ecmascript_whitespace_after_terminal_sanitization() {
        let options = || WrapOptions {
            hang: 0,
            ..WrapOptions::default()
        };
        // leading-bom-trimmed-at-wrap from the upstream v0.1.7 wrap fixtures.
        assert_eq!(
            wrap("aaaa ﻿bbb", Some(4), options()).unwrap(),
            ["aaaa", "bbb"]
        );
        // c1-next-line-removed-before-wrap from the upstream v0.1.7 wrap fixtures.
        assert_eq!(wrap("aaab", Some(4), options()).unwrap(), ["aaab"]);
    }
}
