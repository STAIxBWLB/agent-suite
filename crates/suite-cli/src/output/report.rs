use super::{
    STANDARD, Span, glyph, marker_cell, next_step, paint, section_heading, terminal_text, width,
    wrap,
};
use std::collections::BTreeMap;

type Sanitizer = fn(&str) -> String;

#[derive(Default)]
pub struct ReportOptions {
    pub sanitizer: Option<Sanitizer>,
    pub styles: BTreeMap<String, String>,
    pub unwrap_next: bool,
    pub sanitize_first: bool,
    pub sanitize_chunks: bool,
    pub keep_tokens_whole: bool,
    pub codepoint: bool,
}

pub struct Report {
    pub(super) columns: Option<usize>,
    ascii: bool,
    options: ReportOptions,
    lines: Vec<Vec<Span>>,
}

impl Report {
    pub fn new(columns: Option<usize>, ascii: bool, options: ReportOptions) -> Self {
        Self {
            columns,
            ascii,
            options,
            lines: Vec::new(),
        }
    }

    pub(super) fn clean(&self, raw: &str) -> String {
        match self.options.sanitizer {
            Some(sanitize) if self.options.sanitize_first => terminal_text(&sanitize(raw), false),
            Some(sanitize) => terminal_text(&sanitize(&terminal_text(raw, false)), false),
            None => terminal_text(raw, false),
        }
    }

    fn clean_line(&self, mut line: Vec<Span>) -> Vec<Span> {
        if self.options.sanitizer.is_none() {
            return line;
        }
        if !self.options.sanitize_first {
            for span in &mut line {
                span.text = terminal_text(&span.text, false);
            }
        }
        let joined = line
            .iter()
            .map(|span| span.text.as_str())
            .collect::<String>();
        let clean = self.clean(&joined);
        if clean != joined {
            return vec![Span::plain(clean)];
        }
        for span in &mut line {
            span.text = terminal_text(&span.text, false);
        }
        line
    }

    pub(super) fn push(&mut self, line: Vec<Span>) {
        self.lines.push(self.clean_line(line));
    }

    pub(super) fn wrap_text(&self, text: &str, columns: Option<usize>, whole: bool) -> Vec<String> {
        let chunk = |value: &str| {
            if self.options.sanitize_chunks && self.options.sanitizer.is_some() {
                let mut clean = self.clean(&format!("{value} "));
                clean.pop();
                clean
            } else {
                value.to_owned()
            }
        };
        wrap(
            text,
            columns,
            0,
            chunk,
            whole && self.options.keep_tokens_whole,
            self.options.codepoint,
        )
    }

    fn fit(&self, text: &str, indent: usize) -> Vec<String> {
        self.wrap_text(
            &self.clean(text),
            self.columns
                .map(|columns| columns.saturating_sub(indent).max(10)),
            true,
        )
    }

    pub fn header(&mut self, tool: &str, name: &str, context: Option<&str>) {
        let mut line = vec![Span::role(format!(" {tool} {name}"), "header")];
        if let Some(context) = context.filter(|value| !value.is_empty()) {
            line.push(Span::role(format!("  {context}"), "hint"));
        }
        self.push(line);
    }

    pub fn section(&mut self, name: &str, count: Option<&str>) {
        if self.lines.last().is_some_and(|line| !line.is_empty()) {
            self.push(Vec::new());
        }
        let mut line = vec![section_heading(name, self.ascii)];
        if let Some(count) = count.filter(|value| !value.is_empty()) {
            line.push(Span::role(format!(" ({count})"), "hint"));
        }
        self.push(line);
    }

    pub fn kv(&mut self, rows: &[(String, String)], indent: usize, colon: bool, omit_empty: bool) {
        let rows: Vec<_> = rows
            .iter()
            .filter_map(|(key, value)| {
                let value = self.clean(value);
                if omit_empty && value.trim().is_empty() {
                    return None;
                }
                let suffix = if colon { ":" } else { "" };
                let label = format!("{}{suffix}", self.clean(key));
                Some((width(&label), label, value))
            })
            .collect();
        let pad = rows
            .iter()
            .map(|row| row.0)
            .filter(|width| *width <= 28)
            .max()
            .unwrap_or(0);
        let lead = " ".repeat(indent);
        for (key_width, label, value) in rows {
            let offset = if key_width > 28 {
                indent + 2
            } else {
                indent + pad + 2
            };
            let value = value.trim();
            let values = if value.is_empty() {
                vec![Span::role("(unset)", "hint")]
            } else {
                self.fit(value, offset)
                    .into_iter()
                    .map(|line| Span::role(line, "value"))
                    .collect()
            };
            if key_width > 28 {
                self.push(vec![Span::role(format!("{lead}{label}"), "key")]);
                for value in values {
                    self.push(vec![Span::plain(" ".repeat(offset)), value]);
                }
            } else {
                let mut values = values.into_iter();
                let first = values.next().expect("fit yields at least one line");
                self.push(vec![
                    Span::plain(&lead),
                    Span::role(label, "key"),
                    Span::plain(" ".repeat(pad - key_width + 2)),
                    first,
                ]);
                for value in values {
                    self.push(vec![Span::plain(" ".repeat(offset)), value]);
                }
            }
        }
    }

    pub fn bullet(&mut self, marker: &str, text: &str, nested: bool) {
        let indent = if nested { 4 } else { 2 };
        let mut lines = self.fit(text, indent + 3).into_iter();
        self.push(vec![
            Span::plain(" ".repeat(indent)),
            Span::role(
                marker_cell(marker, self.ascii),
                &STANDARD.markers[marker].role,
            ),
            Span::plain(" "),
            Span::plain(lines.next().expect("fit yields at least one line")),
        ]);
        for line in lines {
            self.push(vec![Span::plain(format!(
                "{}{line}",
                " ".repeat(indent + 3)
            ))]);
        }
    }

    pub fn append(&mut self, lines: Vec<Vec<Span>>) {
        for line in lines {
            self.push(line);
        }
    }

    pub fn line(&mut self, text: &str) {
        for line in self.wrap_text(&self.clean(text), self.columns, true) {
            self.push(vec![Span::plain(line)]);
        }
    }

    pub fn note(&mut self, text: &str, role: &str) {
        for line in self.fit(text, 2) {
            self.push(vec![Span::plain("  "), Span::role(line, role)]);
        }
    }

    pub fn next(&mut self, command: &str) {
        let columns = self.columns.filter(|_| !self.options.unwrap_next);
        let marker = format!("{} ", marker_cell("next", self.ascii));
        for line in next_step(&self.clean(command), &marker, 4, columns) {
            self.push(line);
        }
    }

    pub fn summary(&mut self, failed: usize, warnings: usize, unknown: usize, ok: usize) {
        let warning = if warnings == 1 { "warning" } else { "warnings" };
        let mut line = Vec::new();
        for (count, name, label) in [
            (failed, "fail", "failed"),
            (warnings, "warn", warning),
            (unknown, "unknown", "unknown"),
            (ok, "ok", "ok"),
        ] {
            if count == 0 {
                continue;
            }
            if !line.is_empty() {
                line.push(Span::plain("  "));
            }
            let marker = &STANDARD.markers[name];
            line.push(Span::role(
                format!("{} {count} {label}", glyph(&marker.glyph, self.ascii)),
                &marker.role,
            ));
        }
        if !line.is_empty() {
            if !self.lines.is_empty() {
                self.push(Vec::new());
            }
            self.push(line);
        }
    }

    pub fn render(&self, color: bool) -> Vec<String> {
        self.lines
            .iter()
            .map(|line| paint(&self.clean_line(line.clone()), color, &self.options.styles))
            .collect()
    }
}
