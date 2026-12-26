use crate::{
    Result, edit_bytes,
    receipt::{self, CONFIG_LIMIT, Image, Origin},
};
use serde_json::Value;
use std::ops::Range;
use toml::{Table, Value as Toml};

pub(crate) struct Codec<'a> {
    pub table: &'a [String],
    pub name: &'a str,
}

impl Codec<'_> {
    fn path(&self) -> Vec<&str> {
        self.table
            .iter()
            .map(String::as_str)
            .chain([self.name])
            .collect()
    }

    pub fn read(&self, image: &Image) -> Result<Option<Value>> {
        lookup(&parse(&image.text("")?)?, &self.path())?
            .map(serde_json::to_value)
            .transpose()
            .map_err(Into::into)
    }

    pub fn put(&self, image: &Image, value: Option<&Value>) -> Result<Image> {
        self.edit(image, value, true)
    }

    pub fn edit(&self, image: &Image, value: Option<&Value>, keep_empty: bool) -> Result<Image> {
        let text = image.text("")?;
        let path = self.path();
        let value = value.map(Toml::try_from).transpose()?;
        let mut output = set(&text, &path, value, path.len())?;
        if !keep_empty {
            let table = &path[..path.len() - 1];
            if lookup(&parse(&output)?, table)?
                .and_then(Toml::as_table)
                .is_some_and(Table::is_empty)
            {
                output = set(&output, table, None, 0)?;
            }
        }
        if text == output {
            Ok(image.clone())
        } else {
            Ok(Image::new(output, image.mode))
        }
    }

    /// The image without the table when this entry is the only one in it. `edit`
    /// empties the table first, which can add a header, and a line ending before
    /// it that stays. Released versions did so: a receipt without an origin
    /// keeps that result, which an interrupted undo may have recorded.
    fn without_table(&self, image: &Image) -> Result<Option<Image>> {
        let text = image.text("")?;
        let path = self.path();
        let table = &path[..path.len() - 1];
        let only = lookup(&parse(&text)?, table)?
            .and_then(Toml::as_table)
            .is_some_and(|entries| entries.len() == 1 && entries.contains_key(self.name));
        only.then(|| Ok(Image::new(set(&text, table, None, path.len())?, image.mode)))
            .transpose()
    }

    pub fn has_container(&self, image: &Image) -> Result<bool> {
        let document = parse(&image.text("")?)?;
        Ok(self
            .table
            .first()
            .is_some_and(|root| document.contains_key(root)))
    }

    pub fn restore(
        &self,
        before: &Image,
        after: &Image,
        current: &Image,
        origin: Option<&Origin>,
        pending_result: Option<&str>,
    ) -> Result<Image> {
        if current == after {
            return Ok(before.clone());
        }
        let (file, keep_empty) = match origin {
            Some(origin) => (origin.file, origin.container),
            None => (before.bytes.is_some(), self.has_container(before)?),
        };
        let previous = self.read(before)?;
        // An undo already journalled by a released version must still finish
        // with its recorded image, even when a new undo would keep more text.
        if let Some(result) = pending_result {
            let old =
                self.restore_entry(current, previous.as_ref(), after, origin, file, keep_empty)?;
            if receipt::image_digest(&old)? == result {
                return Ok(old);
            }
        }
        if !keep_empty
            && previous.is_none()
            && statements(&current.text("")?)?
                .iter()
                .any(|unit| unit.header && unit.comment.is_some() && unit.path == self.table)
        {
            return self.edit(current, None, true);
        }
        let restored =
            self.restore_entry(current, previous.as_ref(), after, origin, file, keep_empty)?;
        match origin {
            Some(origin) => rejoin_indentation(restored, origin),
            None => Ok(restored),
        }
    }

    fn restore_entry(
        &self,
        current: &Image,
        previous: Option<&Value>,
        after: &Image,
        origin: Option<&Origin>,
        file: bool,
        keep_empty: bool,
    ) -> Result<Image> {
        let whole = if origin.is_some() && !keep_empty && previous.is_none() {
            self.without_table(current)?
        } else {
            None
        };
        let restored = match whole {
            Some(image) => image,
            None => self.edit(current, previous, keep_empty)?,
        };
        if !file && restored.text("")?.trim().is_empty() {
            return Ok(Image {
                bytes: None,
                mode: current.mode,
            });
        }
        match origin {
            Some(origin) => self.without_added_newline(restored, origin, after),
            None => Ok(restored),
        }
    }

    /// An entry added after a last line without a newline ends that line. Drop
    /// this newline when that gives the original bytes, and only when adding the
    /// entry to them does add it: any other newline came from someone else.
    fn without_added_newline(
        &self,
        restored: Image,
        origin: &Origin,
        after: &Image,
    ) -> Result<Image> {
        let text = restored.text("")?;
        let Some(shorter) = text.strip_suffix('\n') else {
            return Ok(restored);
        };
        let original = Image::new(shorter.strip_suffix('\r').unwrap_or(shorter), restored.mode);
        if receipt::digest(&original.bytes)? != origin.digest {
            return Ok(restored);
        }
        let added = self.put(&original, self.read(after)?.as_ref())?;
        Ok(if added.text("")?.starts_with(text.as_str()) {
            original
        } else {
            restored
        })
    }
}

/// 0.1.46 inserted before the first header but after its indentation. Only
/// the digest from before registration distinguishes that line from user text.
fn rejoin_indentation(restored: Image, origin: &Origin) -> Result<Image> {
    if !origin.file {
        return Ok(restored);
    }
    let text = restored.text("")?;
    let Some(header) = statements(&text)?.into_iter().find(|unit| unit.header) else {
        return Ok(restored);
    };
    let start = header.range.start;
    let Some(prefix) = text[..start].strip_suffix('\n') else {
        return Ok(restored);
    };
    let prefix = prefix.strip_suffix('\r').unwrap_or(prefix);
    let indent = prefix.rsplit('\n').next().unwrap();
    if indent.is_empty() || !indent.bytes().all(|byte| matches!(byte, b' ' | b'\t')) {
        return Ok(restored);
    }
    let candidate = Image::new(format!("{prefix}{}", &text[start..]), restored.mode);
    Ok(if receipt::digest(&candidate.bytes)? == origin.digest {
        candidate
    } else {
        restored
    })
}

fn parse(text: &str) -> Result<Table> {
    if text.len() > CONFIG_LIMIT {
        return Err(crate::refuse(
            "size-limit",
            std::path::Path::new(""),
            "TOML document exceeds 8 MiB",
        ));
    }
    Ok(text.parse()?)
}

fn lookup<'a>(mut document: &'a Table, path: &[&str]) -> Result<Option<&'a Toml>> {
    for (index, part) in path.iter().enumerate() {
        let Some(value) = document.get(*part) else {
            return Ok(None);
        };
        if index == path.len() - 1 {
            return Ok(Some(value));
        }
        document = value
            .as_table()
            .ok_or("expected an unambiguous TOML table")?;
    }
    Ok(None)
}

fn update(document: &mut Table, path: &[&str], value: Option<Toml>) -> Result<()> {
    let (leaf, parents) = path.split_last().ok_or("empty TOML path")?;
    let mut target = document;
    for part in parents {
        target = target
            .entry(*part)
            .or_insert_with(|| Toml::Table(Table::new()))
            .as_table_mut()
            .ok_or("expected an unambiguous TOML parent")?;
    }
    if let Some(value) = value {
        target.insert((*leaf).into(), value);
    } else {
        target.remove(*leaf);
    }
    Ok(())
}

/// Set or remove `path`. An inline table above depth `leaf` is not rewritten.
fn set(text: &str, path: &[&str], value: Option<Toml>, leaf: usize) -> Result<String> {
    let mut expected = parse(text)?;
    if lookup(&expected, path)? == value.as_ref() {
        return Ok(text.to_owned());
    }
    update(&mut expected, path, value.clone())?;
    let units = statements(text)?;
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut edits = Vec::new();
    if let Some(unit) = units
        .iter()
        .find(|unit| !unit.header && prefix(unit.path.iter().map(String::as_str), path))
    {
        if unit.path.len() < leaf {
            return Err("cannot edit one entry without rewriting its inline parent; use standard TOML tables".into());
        }
        let parts = unit.path.iter().map(String::as_str).collect::<Vec<_>>();
        let rendered = if let Some(replacement) = lookup(&expected, &parts)? {
            let original = &text[unit.range.clone()];
            let suffix = unit
                .comment
                .map(|comment| format!(" {}", &text[comment..unit.range.end]))
                .unwrap_or_else(|| {
                    if original.ends_with("\r\n") {
                        "\r\n".into()
                    } else if original.ends_with('\n') {
                        "\n".into()
                    } else {
                        String::new()
                    }
                });
            format!(
                "{} {}{suffix}",
                &text[unit.range.start..=unit.equal.ok_or("missing TOML assignment")?],
                inline(replacement)?
            )
        } else {
            String::new()
        };
        edits.push((unit.range.clone(), rendered));
    } else {
        for unit in units.iter().filter(|unit| {
            prefix(
                path.iter().copied(),
                &unit.path.iter().map(String::as_str).collect::<Vec<_>>(),
            )
        }) {
            edits.push((unit.range.clone(), String::new()));
        }
        if let Some(value) = value {
            let parent = units
                .iter()
                .filter(|unit| {
                    unit.header
                        && !unit.array
                        && unit.path.len() < path.len()
                        && prefix(unit.path.iter().map(String::as_str), path)
                })
                .max_by_key(|unit| unit.path.len());
            let position = parent.map_or_else(
                || {
                    units
                        .iter()
                        .find(|unit| unit.header)
                        .map_or(text.len(), |unit| {
                            // Keep the indentation of the header with it.
                            text[..unit.range.start].trim_end_matches([' ', '\t']).len()
                        })
                },
                |unit| unit.range.end,
            );
            let key = key_literal(&path[parent.map_or(0, |unit| unit.path.len())..])?;
            let first = if position > 0 && text.as_bytes()[position - 1] != b'\n' {
                eol
            } else {
                ""
            };
            edits.push((
                position..position,
                format!("{first}{key} = {}{eol}", inline(&value)?),
            ));
        }
    }
    let mut output = edit_bytes(text.to_owned(), edits);
    for depth in (1..path.len()).rev() {
        let parent = &path[..depth];
        if lookup(&expected, parent)?
            .and_then(Toml::as_table)
            .is_some_and(Table::is_empty)
            && lookup(&parse(&output)?, parent)?.is_none()
        {
            if !output.is_empty() && !output.ends_with('\n') {
                output.push_str(eol);
            }
            output.push_str(&format!("[{}]{eol}", key_literal(parent)?));
        }
    }
    if parse(&output)? != expected {
        return Err("TOML edit changed unrelated values".into());
    }
    Ok(output)
}

fn prefix<'a>(key: impl ExactSizeIterator<Item = &'a str>, path: &[&str]) -> bool {
    key.len() <= path.len() && key.zip(path).all(|(left, right)| left == *right)
}

fn key_literal(path: &[&str]) -> Result<String> {
    Ok(path
        .iter()
        .map(serde_json::to_string)
        .collect::<std::result::Result<Vec<_>, _>>()?
        .join("."))
}

fn inline(value: &Toml) -> Result<String> {
    Ok(match value {
        Toml::String(text) => serde_json::to_string(text)?,
        Toml::Array(values) => format!(
            "[{}]",
            values
                .iter()
                .map(inline)
                .collect::<Result<Vec<_>>>()?
                .join(", ")
        ),
        Toml::Table(values) => {
            let fields = values
                .iter()
                .map(|(key, value)| {
                    Ok(format!(
                        "{} = {}",
                        serde_json::to_string(key)?,
                        inline(value)?
                    ))
                })
                .collect::<Result<Vec<_>>>()?;
            format!("{{ {} }}", fields.join(", "))
        }
        _ => value.to_string(),
    })
}

struct Statement {
    range: Range<usize>,
    equal: Option<usize>,
    comment: Option<usize>,
    path: Vec<String>,
    header: bool,
    array: bool,
}

fn parse_key(source: &str, header: bool) -> Result<Vec<String>> {
    let document = if header {
        parse(source)?
    } else {
        parse(&format!("{source} = 0"))?
    };
    let mut keys = Vec::new();
    let mut table = &document;
    while table.len() == 1 {
        let (key, item) = table.iter().next().expect("one TOML key");
        keys.push(key.to_owned());
        let item = item
            .as_array()
            .and_then(|array| (array.len() == 1).then(|| &array[0]))
            .unwrap_or(item);
        match item.as_table() {
            Some(child) => table = child,
            None => break,
        }
    }
    if keys.is_empty() || (header && !table.is_empty()) {
        return Err("invalid TOML key".into());
    }
    Ok(keys)
}

fn statements(text: &str) -> Result<Vec<Statement>> {
    let bytes = text.as_bytes();
    let mut offset = 0;
    let mut units = Vec::new();
    let mut table = Vec::new();
    while offset < bytes.len() {
        match bytes[offset] {
            byte if byte.is_ascii_whitespace() => {
                offset += 1;
                continue;
            }
            b'#' => {
                offset = line_end(bytes, offset);
                continue;
            }
            _ => {}
        }
        let start = offset;
        let mut equal = None;
        let mut comment = None;
        let mut depth = 0;
        while let Some(&byte) = bytes.get(offset) {
            match byte {
                b'"' | b'\'' => {
                    offset = quoted_end(bytes, offset, byte)?;
                    continue;
                }
                b'#' => {
                    if depth == 0 {
                        comment = Some(offset);
                    }
                    offset = line_end(bytes, offset);
                    if depth == 0 {
                        break;
                    }
                    continue;
                }
                b'[' | b'{' => depth += 1,
                b']' | b'}' => depth -= 1,
                b'=' if depth == 0 && equal.is_none() => equal = Some(offset),
                _ => {}
            }
            offset += 1;
            if byte == b'\n' && depth == 0 {
                break;
            }
            if !(0..=32).contains(&depth) {
                return Err("invalid TOML nesting".into());
            }
        }
        let header = bytes[start] == b'[';
        let array = header && bytes.get(start + 1) == Some(&b'[');
        let path = if header {
            table = parse_key(text[start..comment.unwrap_or(offset)].trim(), true)?;
            table.clone()
        } else {
            let end = equal.ok_or("missing TOML assignment")?;
            let mut path = table.clone();
            path.extend(parse_key(&text[start..end], false)?);
            path
        };
        units.push(Statement {
            range: start..offset,
            equal,
            comment,
            path,
            header,
            array,
        });
    }
    Ok(units)
}

fn line_end(bytes: &[u8], offset: usize) -> usize {
    bytes[offset..]
        .iter()
        .position(|byte| *byte == b'\n')
        .map_or(bytes.len(), |length| offset + length + 1)
}

fn quoted_end(bytes: &[u8], start: usize, quote: u8) -> Result<usize> {
    let multi = bytes.get(start..start + 3) == Some(&[quote; 3]);
    let mut offset = start + if multi { 3 } else { 1 };
    while let Some(&byte) = bytes.get(offset) {
        if quote == b'"' && byte == b'\\' {
            offset += 2;
        } else if byte == quote {
            if !multi {
                return Ok(offset + 1);
            }
            let run = bytes[offset..]
                .iter()
                .take_while(|byte| **byte == quote)
                .count();
            offset += run;
            if run >= 3 {
                return Ok(offset);
            }
        } else {
            offset += 1;
        }
    }
    Err("unterminated TOML string".into())
}
