//! Format-preserving edits of arrays inside one JSON object, used for the
//! suite-owned Claude Code hook groups.

use super::{Object, object, value_end, whitespace};
use crate::{Result, receipt::Image};
use serde_json::Value;
use std::ops::Range;

/// Append entries to arrays in an object without re-encoding their existing siblings.
pub(crate) fn append_arrays(
    image: &Image,
    container: &str,
    additions: &[(&str, Value)],
) -> Result<Image> {
    let text = image.text("{}\n")?;
    let _: serde_json::Map<String, Value> = serde_json::from_str(&text)?;
    let root = object(&text, whitespace(text.as_bytes(), 0))?;
    let Some(index) = root.unique_member(container)? else {
        let value: serde_json::Map<String, Value> = additions
            .iter()
            .map(|(key, value)| (key.to_string(), Value::Array(vec![value.clone()])))
            .collect();
        let edit = root.insert(format!(
            "{}:{}",
            serde_json::to_string(container)?,
            serde_json::to_string(&value)?
        ));
        return Ok(Image::new(crate::edit_bytes(text, vec![edit]), image.mode));
    };
    let mut text = text;
    let start = root.members[index].value.start;
    for (key, entry) in additions {
        let arrays = object(&text, start)?;
        let rendered = serde_json::to_string(entry)?;
        let edit = if let Some(index) = arrays.unique_member(key)? {
            let range = arrays.members[index].value.clone();
            let existing: Vec<Value> = serde_json::from_str(&text[range.clone()])?;
            if existing.contains(entry) {
                return Err(format!(
                    "an identical {key} hook group already exists without a suite receipt; remove that group from the settings file, then rerun asuite sync --hosts hooks --apply"
                )
                .into());
            }
            // Insert before the final bracket using the last value's end when
            // present, leaving trailing whitespace in its original position.
            let at = text.as_bytes()[range.start + 1..range.end - 1]
                .iter()
                .rposition(|byte| !byte.is_ascii_whitespace())
                .map_or(range.start + 1, |offset| range.start + 2 + offset);
            let prefix = if existing.is_empty() { "" } else { "," };
            (at..at, format!("{prefix}{rendered}"))
        } else {
            arrays.insert(format!("{}:[{rendered}]", serde_json::to_string(key)?))
        };
        text.replace_range(edit.0, &edit.1);
    }
    Ok(Image::new(text, image.mode))
}

impl Object {
    fn unique_member(&self, key: &str) -> Result<Option<usize>> {
        let mut matches = self
            .members
            .iter()
            .enumerate()
            .filter(|(_, member)| member.name == key)
            .map(|(index, _)| index);
        let selected = matches.next();
        if matches.next().is_some() {
            return Err(format!("duplicate JSON field {key}").into());
        }
        Ok(selected)
    }
}

/// Element ranges of the JSON array starting at `start`, each with the range
/// to delete so the separators stay valid.
fn array_elements(text: &str, start: usize) -> Result<Vec<(Range<usize>, Range<usize>)>> {
    let data = text.as_bytes();
    if data.get(start) != Some(&b'[') {
        return Err("expected a JSON array".into());
    }
    let mut values = Vec::new();
    let mut at = whitespace(data, start + 1);
    while data.get(at) != Some(&b']') {
        let end = value_end(data, at)?;
        let next = whitespace(data, end);
        let comma = (data.get(next) == Some(&b',')).then_some(next);
        values.push((at..end, comma));
        at = comma.map_or(next, |comma| whitespace(data, comma + 1));
    }
    Ok(values
        .iter()
        .enumerate()
        .map(|(index, (value, comma))| {
            let delete = match comma {
                Some(comma) => value.start..whitespace(data, comma + 1),
                None if index > 0 => {
                    let previous = values[index - 1].1.expect("comma between elements");
                    previous..value.end
                }
                None => value.clone(),
            };
            (value.clone(), delete)
        })
        .collect())
}

/// Whether each `(key, entry)` appears in the `container.key` array.
pub(crate) fn arrays_contain(
    image: &Image,
    container: &str,
    entries: &[(&str, Value)],
) -> Result<bool> {
    let Some(text) = image.decode()?.map(String::from_utf8).transpose()? else {
        return Ok(false);
    };
    let root: Value = serde_json::from_str(&text)?;
    Ok(entries.iter().all(|(key, entry)| {
        root[container][key]
            .as_array()
            .is_some_and(|items| items.contains(entry))
    }))
}

/// Remove each `(key, entry)` from the `container.key` array, leaving every
/// other byte of the file unchanged.
pub(crate) fn remove_from_arrays(
    image: &Image,
    container: &str,
    entries: &[(&str, Value)],
) -> Result<Image> {
    let Some(mut text) = image.decode()?.map(String::from_utf8).transpose()? else {
        return Ok(image.clone());
    };
    for (key, entry) in entries {
        let _: serde_json::Map<String, Value> = serde_json::from_str(&text)?;
        let root = object(&text, whitespace(text.as_bytes(), 0))?;
        let Some(index) = root.unique_member(container)? else {
            continue;
        };
        let arrays = object(&text, root.members[index].value.start)?;
        let Some(index) = arrays.unique_member(key)? else {
            continue;
        };
        let start = arrays.members[index].value.start;
        let found = array_elements(&text, start)?
            .into_iter()
            .find(|(value, _)| {
                serde_json::from_str::<Value>(&text[value.clone()])
                    .is_ok_and(|value| value == *entry)
            });
        if let Some((_, delete)) = found {
            text.replace_range(delete, "");
        }
    }
    Ok(Image::new(text, image.mode))
}
