mod table;
pub use table::{TableCell, TableOptions};

mod report;
pub use report::{Report, ReportOptions};

use regex::Regex;
use serde::Deserialize;
use std::{collections::BTreeMap, io::IsTerminal, sync::LazyLock};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

const ESC: char = 27 as char;
const TOKENS: &str = include_str!("../../../contracts/cli-output/tokens/v1.json");

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Tokens {
    roles: BTreeMap<String, String>,
    markers: BTreeMap<String, Marker>,
    section_marker: Glyph,
}

#[derive(Deserialize)]
struct Glyph {
    glyph: String,
    ascii: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Marker {
    #[serde(flatten)]
    glyph: Glyph,
    role: String,
    width: usize,
    ascii_width: usize,
}

static STANDARD: LazyLock<Tokens> =
    LazyLock::new(|| serde_json::from_str(TOKENS).expect("vendored output tokens are valid"));

pub fn terminal_text(input: &str, single_line: bool) -> String {
    static SEQUENCES: LazyLock<[Regex; 4]> = LazyLock::new(|| {
        [
            format!(
                r"{ESC}\][^{bell}{ESC}]*(?:{bell}|{ESC}\\|$)",
                bell = 7 as char
            ),
            format!(r"(?s){ESC}[P_X^].*?(?:{ESC}\\|$)"),
            format!(
                r"(?:{ESC}\[|{csi})[0-?]*[ -/]*(?:[@-~]|$)",
                csi = 155 as char
            ),
            format!(r"{ESC}[^\n]?"),
        ]
        .map(|pattern| Regex::new(&pattern).expect("valid terminal sequence pattern"))
    });
    let mut text = input.replace("\r\n", "\n").replace('\r', "\n");
    for (index, pattern) in SEQUENCES.iter().enumerate() {
        if index == 2 {
            text = text
                .split('\n')
                .map(|line| pattern.replace_all(line, ""))
                .collect::<Vec<_>>()
                .join("\n");
        } else {
            text = pattern.replace_all(&text, "").into_owned();
        }
    }
    text.chars()
        .filter_map(
            |character| match (single_line, character.is_control(), character) {
                (true, true, _) => Some(' '),
                (_, false, _) | (false, _, '\n' | '\t') => Some(character),
                _ => None,
            },
        )
        .collect()
}

pub fn resolve_color(
    color: Option<&str>,
    tool: &str,
    tty: bool,
    env: impl Fn(&str) -> Option<String>,
) -> Result<bool, String> {
    match color {
        Some("always") => return Ok(true),
        Some("never") => return Ok(false),
        Some("auto") | None => {}
        _ => {
            return Err(format!(
                "usage: {tool} <command> [--color=auto|always|never]"
            ));
        }
    }
    if env("NO_COLOR").is_some_and(|value| !value.is_empty()) {
        return Ok(false);
    }
    if ["FORCE_COLOR", "CLICOLOR_FORCE"]
        .iter()
        .any(|name| env(name).is_some_and(|value| !value.is_empty() && value != "0"))
    {
        return Ok(true);
    }
    if ["FORCE_COLOR", "CLICOLOR"]
        .iter()
        .any(|name| env(name).as_deref() == Some("0"))
    {
        return Ok(false);
    }
    Ok(tty && env("TERM").as_deref() != Some("dumb"))
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, serde::Serialize)]
#[serde(default)]
pub struct Span {
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub style: Option<String>,
}

impl Span {
    fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            ..Self::default()
        }
    }

    fn role(text: impl Into<String>, role: &str) -> Self {
        Self {
            role: Some(role.into()),
            ..Self::plain(text)
        }
    }
}

pub fn paint(spans: &[Span], color: bool, styles: &BTreeMap<String, String>) -> String {
    static SGR: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(&format!(r"^{ESC}\[[0-9;]+m$")).expect("valid SGR pattern"));
    let mut output = String::new();
    for span in spans {
        let text = terminal_text(&span.text, false);
        let role = span.role.as_ref().and_then(|role| STANDARD.roles.get(role));
        let style = span.style.as_ref().and_then(|style| styles.get(style));
        if !color || text.is_empty() {
            output.push_str(&text);
        } else if let Some(role) = role.filter(|role| !role.is_empty()) {
            output.push_str(&format!("{ESC}[{role}m{text}{ESC}[0m"));
        } else if role.is_none()
            && let Some(style) = style.filter(|style| SGR.is_match(style))
        {
            output.push_str(&format!("{style}{text}{ESC}[0m"));
        } else {
            output.push_str(&text);
        }
    }
    output
}

fn width(text: &str) -> usize {
    UnicodeWidthStr::width(text)
}

fn glyph(glyph: &Glyph, ascii: bool) -> &str {
    if ascii { &glyph.ascii } else { &glyph.glyph }
}

pub fn marker_cell(name: &str, ascii: bool) -> String {
    let marker = &STANDARD.markers[name];
    let width = if ascii {
        marker.ascii_width
    } else {
        marker.width
    };
    format!(
        "{}{}",
        glyph(&marker.glyph, ascii),
        " ".repeat(2usize.saturating_sub(width))
    )
}

pub fn section_heading(name: &str, ascii: bool) -> Span {
    Span::role(
        format!("{} {name}", glyph(&STANDARD.section_marker, ascii)),
        "section",
    )
}

pub fn usage_error(what: &str) -> String {
    let tty = std::io::stderr().is_terminal();
    let env = |name: &str| std::env::var(name).ok();
    let locale = ["LC_ALL", "LC_CTYPE", "LANG"]
        .into_iter()
        .filter_map(env)
        .find(|value| !value.is_empty())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let ascii = !locale.contains("utf-8") && !locale.contains("utf8");
    let columns = env("COLUMNS")
        .and_then(|value| value.parse().ok())
        .filter(|value| *value > 0);
    error_spans("asuite", what, "", tty, ascii, None, columns)
        .iter()
        .map(|line| {
            paint(
                line,
                resolve_color(None, "asuite", tty, env).unwrap_or(false),
                &BTreeMap::new(),
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn wrap(
    input: &str,
    columns: Option<usize>,
    hang: usize,
    sanitize: impl Fn(&str) -> String,
    keep_tokens_whole: bool,
    codepoint: bool,
) -> Vec<String> {
    static TOKENS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\s+|\S+").expect("valid whitespace pattern"));
    let text = terminal_text(input, false).replace('\t', " ");
    let Some(columns) = columns else {
        return text.split('\n').map(str::to_owned).collect();
    };
    let mut lines = Vec::new();
    for part in text.split('\n') {
        let trimmed = part.trim_start();
        let lead = width(&part[..part.len() - trimmed.len()]).min(columns / 2);
        let pad = " ".repeat(lead.saturating_add(hang).min(columns / 2));
        let first = lines.len();
        let mut start = " ".repeat(lead);
        let mut line = start.clone();
        let mut push = |line: &mut String, start: &mut String| {
            lines.push(sanitize(line.trim_end()));
            start.clone_from(&pad);
            line.clone_from(start);
        };
        for token in TOKENS.find_iter(trimmed).map(|item| item.as_str()) {
            let fits = |prefix: &str, suffix: &str| {
                width(&sanitize(&format!("{prefix}{suffix}"))) <= columns
            };
            if fits(&line, token) {
                line.push_str(token);
                continue;
            }
            if line != start {
                push(&mut line, &mut start);
            }
            if token.starts_with(char::is_whitespace) {
                continue;
            }
            if keep_tokens_whole {
                line.push_str(token);
                continue;
            }
            let mut chars = token.char_indices().peekable();
            let codepoints = std::iter::from_fn(|| {
                let (at, _) = chars.next()?;
                Some(&token[at..chars.peek().map_or(token.len(), |(next, _)| *next)])
            });
            let segments: Box<dyn Iterator<Item = &str>> = if codepoint {
                Box::new(codepoints)
            } else {
                Box::new(token.graphemes(true))
            };
            for segment in segments {
                if line != start && !fits(&line, segment) {
                    push(&mut line, &mut start);
                }
                line.push_str(segment);
            }
        }
        if line != start || lines.len() == first {
            lines.push(sanitize(line.trim_end()));
        }
    }
    lines
}

fn command_words(command: &str) -> Vec<&str> {
    let mut words = Vec::new();
    let mut start = None;
    let mut quote = None;
    let mut escaped = false;
    for (index, character) in command.char_indices() {
        if escaped {
            escaped = false;
        } else if character == '\\' && quote != Some('\'') {
            escaped = true;
        } else if let Some(active) = quote {
            if active == character {
                quote = None;
            }
        } else if matches!(character, '\'' | '"' | '`') {
            quote = Some(character);
        } else if start.is_none() && character == '#' {
            words.push(&command[index..]);
            return words;
        } else if matches!(character, ' ' | '\t') {
            if let Some(begin) = start.take() {
                words.push(&command[begin..index]);
            }
            continue;
        }
        start.get_or_insert(index);
    }
    if let Some(begin) = start {
        words.push(&command[begin..]);
    }
    words
}

fn next_step(text: &str, marker: &str, indent: usize, columns: Option<usize>) -> Vec<Vec<Span>> {
    let prefix = " ".repeat(indent);
    let Some(columns) = columns
        .filter(|columns| !text.contains('\n') && indent + width(marker) + width(text) > *columns)
    else {
        return vec![vec![
            Span::plain(prefix),
            Span::role(format!("{marker}{text}"), "accent"),
        ]];
    };
    let room = columns.saturating_sub(indent + width(marker)).max(1);
    let mut lines = Vec::new();
    let mut line = String::new();
    for word in command_words(text) {
        if !line.is_empty() && width(&line) + 1 + width(word) > room.saturating_sub(2) {
            line.push_str(" \\");
            lines.push(std::mem::take(&mut line));
        } else if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    if line.is_empty() {
        line = text.to_owned();
    }
    lines.push(line);
    lines
        .into_iter()
        .enumerate()
        .map(|(index, part)| {
            if index == 0 {
                vec![
                    Span::plain(&prefix),
                    Span::role(format!("{marker}{part}"), "accent"),
                ]
            } else {
                vec![
                    Span::plain(" ".repeat(indent + width(marker))),
                    Span::role(part, "accent"),
                ]
            }
        })
        .collect()
}

fn wrap_spans(spans: &[Span], columns: Option<usize>, hang: usize) -> Vec<Vec<Span>> {
    let whole = terminal_text(
        &spans
            .iter()
            .map(|span| span.text.as_str())
            .collect::<String>(),
        false,
    );
    let mut clean: Vec<_> = spans
        .iter()
        .cloned()
        .map(|mut span| {
            span.text = terminal_text(&span.text, false);
            span
        })
        .collect();
    let text = clean
        .iter()
        .map(|span| span.text.as_str())
        .collect::<String>();
    if text != whole {
        clean = vec![Span::plain(whole)];
    }
    if columns.is_none() {
        return vec![clean];
    }
    for span in &mut clean {
        span.text = span.text.replace('\t', " ");
    }
    let text = clean
        .iter()
        .map(|span| span.text.as_str())
        .collect::<String>();
    let mut cursor = 0;
    wrap(&text, columns, hang, str::to_owned, false, false)
        .into_iter()
        .map(|line| {
            let content = line.trim_start();
            if content.is_empty() {
                return vec![Span::plain(line)];
            }
            let start = cursor
                + text[cursor..]
                    .find(content)
                    .expect("wrapped text comes from source");
            let end = start + content.len();
            cursor = end;
            let mut result = Vec::new();
            if content.len() != line.len() {
                result.push(Span::plain(&line[..line.len() - content.len()]));
            }
            let mut offset = 0;
            for span in &clean {
                let next = offset + span.text.len();
                if next > start && offset < end {
                    let mut piece = span.clone();
                    piece.text = span.text
                        [start.saturating_sub(offset)..(end - offset).min(span.text.len())]
                        .to_owned();
                    result.push(piece);
                }
                offset = next;
                if offset >= end {
                    break;
                }
            }
            result
        })
        .collect()
}

fn error_spans(
    tool: &str,
    what: &str,
    why: &str,
    tty: bool,
    ascii: bool,
    next: Option<&str>,
    columns: Option<usize>,
) -> Vec<Vec<Span>> {
    let clean = |text| terminal_text(text, false);
    let mut message = format!("{}: {}", clean(tool), clean(what));
    if !why.is_empty() {
        message.push_str(": ");
        message.push_str(&clean(why));
    }
    let fail = &STANDARD.markers["fail"];
    let mut first = Vec::new();
    if tty {
        first.push(Span::role(
            format!("{} ", glyph(&fail.glyph, ascii)),
            &fail.role,
        ));
    }
    first.push(Span::plain(message));
    let mut lines = wrap_spans(&first, columns, 0);
    if let Some(next) = next.filter(|next| !next.is_empty()) {
        let marker = format!("{} ", glyph(&STANDARD.markers["next"].glyph, ascii));
        lines.extend(next_step(&clean(next), &marker, 2, columns));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn fixtures(name: &str) -> Vec<Value> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../contracts/cli-output/fixtures/v1")
            .join(name);
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    #[test]
    fn terminal_text_fixtures() {
        for case in fixtures("text.json") {
            assert_eq!(
                terminal_text(
                    case["input"].as_str().unwrap(),
                    case["options"]["singleLine"].as_bool().unwrap_or(false)
                ),
                case["expected"],
                "{}",
                case["id"]
            );
        }
    }

    #[test]
    fn marker_fixtures() {
        for case in fixtures("markers.json") {
            let name = case["name"].as_str().unwrap();
            assert_eq!(marker_cell(name, false), case["utf8"]);
            assert_eq!(marker_cell(name, true), case["ascii"]);
        }
    }

    #[test]
    fn wrap_fixtures() {
        for case in fixtures("wrap.json") {
            assert_eq!(
                serde_json::to_value(wrap(
                    case["input"].as_str().unwrap(),
                    case["columns"].as_u64().map(|value| value as usize),
                    case["hang"].as_u64().unwrap_or(4) as usize,
                    str::to_owned,
                    false,
                    case["split"] == "codepoint"
                ))
                .unwrap(),
                case["expected"],
                "{}",
                case["id"]
            );
        }
    }
}

#[cfg(test)]
mod fixture_tests;
