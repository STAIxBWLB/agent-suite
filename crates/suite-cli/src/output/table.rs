use super::{Report, Span, width};
use serde::Deserialize;
use unicode_segmentation::UnicodeSegmentation;

#[derive(Default, Deserialize)]
#[serde(default)]
#[serde(rename_all = "camelCase")]
pub struct TableOptions {
    indent: Option<usize>,
    drop_empty_columns: Option<bool>,
    header_case: Option<HeaderCase>,
    empty_cell: Option<EmptyCell>,
    widths: Option<Vec<usize>>,
    column_caps: Option<Vec<Option<ColumnCap>>>,
    clip: bool,
    heading_style: Option<String>,
    separator_style: Option<SeparatorStyle>,
    raw_last_cell: bool,
    prewrapped: Option<Prewrapped>,
}

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum HeaderCase {
    Upper,
    Preserve,
}
#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum EmptyCell {
    Dash,
    Blank,
}
#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum SeparatorStyle {
    Plain,
    Preceding,
}
#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Prewrapped {
    Body,
    All,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ColumnCap {
    Cells(usize),
    Relative(RelativeCap),
}
#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum RelativeCap {
    Third,
}

#[derive(Deserialize)]
#[serde(untagged)]
pub enum TableCell {
    Text(String),
    Styled(Span),
}

impl Report {
    pub fn table(
        &mut self,
        head: &[String],
        rows: &[Vec<TableCell>],
        flexible: usize,
        options: &TableOptions,
    ) -> Result<(), &'static str> {
        if head.is_empty() {
            return Ok(());
        }
        if flexible >= head.len() {
            return Err("flexible column is out of range");
        }
        if options.widths.as_ref().is_some_and(|widths| {
            widths.len() != head.len()
                || widths.iter().enumerate().any(|(index, width)| {
                    *width == 0 && (options.prewrapped.is_none() || index != flexible)
                })
        }) {
            return Err(
                "table widths must contain one positive integer per column, or zero for a prewrapped flexible column",
            );
        }
        if options.column_caps.as_ref().is_some_and(|caps| {
            caps.len() != head.len()
                || caps
                    .iter()
                    .any(|cap| matches!(cap, Some(ColumnCap::Cells(0))))
        }) {
            return Err(
                "table column caps must contain one positive integer, third, or null per column",
            );
        }

        let indent = options.indent.unwrap_or(2);
        let raw_last = options.raw_last_cell && flexible == head.len() - 1;
        let flatten = |text: &str| {
            let flat = text.replace(['\n', '\t'], " ");
            if options.prewrapped.is_some() && text.contains('\t') {
                self.clean(&flat)
            } else {
                flat
            }
        };
        let headings: Vec<_> = head
            .iter()
            .map(|text| {
                let text = self.clean(text);
                if options.header_case == Some(HeaderCase::Preserve) {
                    text
                } else {
                    text.to_uppercase()
                }
            })
            .collect();
        let cells: Vec<Vec<_>> = rows
            .iter()
            .map(|row| {
                (0..head.len())
                    .map(|index| {
                        let mut cell = match row.get(index) {
                            Some(TableCell::Text(text)) => Span::plain(text),
                            Some(TableCell::Styled(span)) => span.clone(),
                            None => Span::default(),
                        };
                        cell.text = self.clean(&cell.text);
                        if raw_last && index == flexible {
                            return cell;
                        }
                        cell.text = flatten(&cell.text);
                        if cell.text.is_empty() && options.empty_cell != Some(EmptyCell::Blank) {
                            cell.text = "-".into();
                        }
                        if cell.text == "-"
                            && cell.role.is_none()
                            && cell.style.is_none()
                            && options.prewrapped.is_none()
                        {
                            cell.role = Some("hint".into());
                        }
                        cell
                    })
                    .collect()
            })
            .collect();
        let kept: Vec<_> = (0..head.len())
            .filter(|&column| {
                options.drop_empty_columns == Some(false)
                    || cells
                        .iter()
                        .any(|row| !matches!(row[column].text.as_str(), "-" | ""))
            })
            .collect();
        let Some(last) = kept.len().checked_sub(1) else {
            return Ok(());
        };
        let flex_at = kept.iter().position(|&column| column == flexible);

        let mut widths: Vec<_> = kept
            .iter()
            .map(|&column| {
                if let Some(widths) = &options.widths {
                    return widths[column];
                }
                let natural = width(&headings[column]).max(
                    cells
                        .iter()
                        .map(|row| width(&row[column].text))
                        .max()
                        .unwrap_or(0),
                );
                let cap = match options
                    .column_caps
                    .as_ref()
                    .and_then(|caps| caps[column].as_ref())
                {
                    Some(ColumnCap::Relative(RelativeCap::Third)) => {
                        (self.columns.unwrap_or(96) / 3).max(24)
                    }
                    Some(ColumnCap::Cells(cells)) => *cells,
                    None if column != flexible => 32,
                    None => natural,
                };
                cap.min(natural)
            })
            .collect();
        if let Some(columns) = self.columns.filter(|_| options.widths.is_none()) {
            let available = columns.saturating_sub(indent + 2 * last).max(kept.len());
            let minimum = if flex_at.is_some() {
                (available - last).clamp(1, 10)
            } else {
                1
            };
            let mut total: usize = widths.iter().sum();
            if let Some(flex) = flex_at {
                let other = total - widths[flex];
                widths[flex] = widths[flex]
                    .min(available.saturating_sub(other))
                    .max(minimum);
                total = other + widths[flex];
            }
            while total > available {
                let largest = widths
                    .iter()
                    .enumerate()
                    .rev()
                    .filter(|(index, width)| {
                        **width > if Some(*index) == flex_at { minimum } else { 1 }
                    })
                    .max_by_key(|(_, width)| **width);
                let Some((index, _)) = largest else { break };
                widths[index] -= 1;
                total -= 1;
            }
        }

        let preceding = options.separator_style == Some(SeparatorStyle::Preceding);
        let layout = |report: &Report, drafts: &[(Vec<String>, Span)]| {
            let height = drafts
                .iter()
                .map(|(lines, _)| lines.len())
                .max()
                .unwrap_or(0);
            (0..height)
                .map(|line| {
                    let mut spans = vec![Span::plain(" ".repeat(indent))];
                    for (index, (lines, style)) in drafts.iter().enumerate() {
                        let value = lines.get(line).map_or("", String::as_str);
                        let unpadded = index == last
                            && (options.prewrapped.is_none()
                                || (raw_last && kept[index] == flexible));
                        let padding = if unpadded {
                            0
                        } else {
                            widths[index].saturating_sub(width(value))
                        };
                        let separator = usize::from(preceding && index < last) * 2;
                        let text = format!("{value}{}", " ".repeat(padding + separator));
                        let text = if preceding { report.clean(&text) } else { text };
                        let mut cell = if !value.is_empty() || (preceding && line < lines.len()) {
                            style.clone()
                        } else {
                            Span::default()
                        };
                        cell.text = text;
                        spans.push(cell);
                        if !preceding && index < last {
                            spans.push(Span::plain("  "));
                        }
                    }
                    spans
                })
                .collect::<Vec<_>>()
        };

        let header_style = options.heading_style.as_ref().map_or_else(
            || Span::role("", "key"),
            |style| Span {
                style: Some(style.clone()),
                ..Span::default()
            },
        );
        let heading_lines = kept
            .iter()
            .enumerate()
            .map(|(index, &column)| {
                let heading = &headings[column];
                let limit = widths[index];
                let mut lines = if options.prewrapped == Some(Prewrapped::All) {
                    vec![heading.clone()]
                } else {
                    self.wrap_text(heading, Some(limit.max(1)), false)
                };
                if options.prewrapped.is_some() && !(raw_last && column == flexible) {
                    for line in &mut lines {
                        *line = self.clip_cell(&flatten(line), limit, true);
                    }
                }
                (lines, header_style.clone())
            })
            .collect::<Vec<_>>();
        self.append(layout(self, &heading_lines));

        for row in &cells {
            let drafts = kept
                .iter()
                .enumerate()
                .map(|(index, &column)| {
                    let cell = &row[column];
                    let value = &cell.text;
                    let limit = widths[index];
                    let lines = if raw_last && column == flexible {
                        vec![value.clone()]
                    } else if options.prewrapped.is_some() {
                        vec![self.clip_cell(value, limit, true)]
                    } else if column != flexible && options.clip && width(value) > limit.max(1) {
                        vec![self.clip_cell(value, limit.max(1), false)]
                    } else if column != flexible
                        && value.contains('/')
                        && width(value) > limit
                        && limit > 3
                    {
                        vec![shorten_path(value, limit)]
                    } else {
                        self.wrap_text(value, Some(limit.max(1)), column == flexible)
                    };
                    (lines, cell.clone())
                })
                .collect::<Vec<_>>();
            self.append(layout(self, &drafts));
        }
        Ok(())
    }

    fn clip_cell(&self, value: &str, limit: usize, prewrapped: bool) -> String {
        if width(value) <= limit {
            return value.to_owned();
        }
        let marker = ".".repeat(limit.min(3));
        if prewrapped {
            let mut prefix = String::new();
            for character in value.chars() {
                let candidate = format!("{prefix}{character}");
                if width(&self.clean(&candidate)) > limit - marker.len() {
                    break;
                }
                prefix = candidate;
            }
            return self.clean(&prefix) + &marker;
        }
        let mut prefix = String::new();
        for cluster in value.graphemes(true) {
            if width(&self.clean(&format!("{prefix}{cluster}{marker}"))) > limit {
                break;
            }
            prefix.push_str(cluster);
        }
        self.clean(&(prefix + &marker))
    }
}

fn shorten_path(value: &str, width_limit: usize) -> String {
    let mut parts = value.chars();
    let mut left = String::new();
    let mut right = String::new();
    while width(&left) < (width_limit - 3) / 2 {
        let Some(character) = parts.next() else { break };
        left.push(character);
    }
    for character in parts.rev() {
        if width(&format!("{left}...{character}{right}")) > width_limit {
            break;
        }
        right.insert(0, character);
    }
    format!("{left}...{right}")
}
