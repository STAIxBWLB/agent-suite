use crate::{
    Result,
    receipt::{CONFIG_LIMIT, Image},
};
use serde_json::Value;
use std::{collections::BTreeSet, ops::Range};

pub(crate) struct Codec<'a> {
    pub key: &'a str,
    pub aliases: &'a [String],
    pub name: &'a str,
    pub prefer_canonical: bool,
}

struct Member {
    name: String,
    key: Range<usize>,
    value: Range<usize>,
    comma: Option<usize>,
}

struct Object {
    close: usize,
    members: Vec<Member>,
}

struct Document {
    text: String,
    root: Object,
    container: Option<usize>,
    servers: Option<Object>,
    owned: Option<usize>,
}

#[derive(Default)]
struct Put<'a> {
    key: Option<&'a str>,
    keep_empty: bool,
    raw: Option<&'a str>,
    empty_container: Option<&'a str>,
}

impl Codec<'_> {
    fn document(&self, image: &Image) -> Result<Document> {
        let text = image.text("{}")?;
        if text.len() > CONFIG_LIMIT {
            return Err(crate::refuse(
                "size-limit",
                std::path::Path::new(""),
                "JSON document exceeds 8 MiB",
            ));
        }
        let _: Value = serde_json::from_str(&text)?;
        let root = object(&text, whitespace(text.as_bytes(), 0))?;
        let canonical: Vec<_> = root
            .members
            .iter()
            .enumerate()
            .filter(|(_, member)| member.name == self.key)
            .map(|(index, _)| index)
            .collect();
        let containers = if self.prefer_canonical && !canonical.is_empty() {
            canonical
        } else {
            root.members
                .iter()
                .enumerate()
                .filter(|(_, member)| {
                    member.name == self.key || self.aliases.contains(&member.name)
                })
                .map(|(index, _)| index)
                .collect()
        };
        if containers.len() > 1 {
            return Err("ambiguous MCP container".into());
        }
        let container = containers.first().copied();
        let servers = container
            .map(|index| object(&text, root.members[index].value.start))
            .transpose()?;
        let mut owned = None;
        if let Some(servers) = &servers {
            for (index, member) in servers
                .members
                .iter()
                .enumerate()
                .filter(|(_, member)| member.name == self.name)
            {
                if owned.replace(index).is_some() {
                    return Err("duplicate owned entry".into());
                }
                unique_keys(&text, member.value.clone())?;
            }
        }
        Ok(Document {
            text,
            root,
            container,
            servers,
            owned,
        })
    }

    pub fn read(&self, image: &Image) -> Result<Option<Value>> {
        self.document(image)?.entry()
    }

    pub fn put(&self, image: &Image, value: Option<&Value>) -> Result<Image> {
        self.edit(image, value, Put::default())
    }

    pub fn put_with_empty(
        &self,
        image: &Image,
        value: Option<&Value>,
        keep_empty: bool,
    ) -> Result<Image> {
        self.edit(
            image,
            value,
            Put {
                keep_empty,
                ..Put::default()
            },
        )
    }

    fn edit(&self, image: &Image, value: Option<&Value>, options: Put<'_>) -> Result<Image> {
        let document = self.document(image)?;
        let mut edits = Vec::new();
        let container = document.container();
        let force_canonical = self.prefer_canonical
            && container.is_some_and(|member| member.name == self.key)
            && document
                .root
                .members
                .iter()
                .any(|member| self.aliases.contains(&member.name));
        let key = if force_canonical {
            self.key
        } else {
            options.key.unwrap_or(self.key)
        };
        let rendered = |value: &Value| {
            options
                .raw
                .map(str::to_owned)
                .map_or_else(|| serde_json::to_string(value), Ok)
        };
        match (container, &document.servers) {
            (None, _) => {
                let body = match value {
                    Some(value) => format!(
                        "{{{}:{}}}",
                        serde_json::to_string(self.name)?,
                        rendered(value)?
                    ),
                    None if options.keep_empty => {
                        options.empty_container.unwrap_or("{}").to_owned()
                    }
                    None => return Ok(image.clone()),
                };
                edits.push(
                    document
                        .root
                        .insert(format!("{}:{body}", serde_json::to_string(key)?)),
                );
            }
            (Some(_), Some(servers))
                if value.is_none()
                    && !options.keep_empty
                    && servers
                        .members
                        .iter()
                        .all(|member| member.name == self.name) =>
            {
                edits.push(document.root.remove(document.container.unwrap()));
            }
            (Some(container), Some(servers)) => {
                if container.name != key {
                    edits.push((container.key.clone(), serde_json::to_string(key)?));
                }
                match (value, document.owned) {
                    (None, Some(index)) => edits.push(servers.remove(index)),
                    (Some(value), owned) if document.entry()?.as_ref() != Some(value) => {
                        let value = rendered(value)?;
                        edits.push(if let Some(index) = owned {
                            (servers.members[index].value.clone(), value)
                        } else {
                            servers.insert(format!("{}:{value}", serde_json::to_string(self.name)?))
                        });
                    }
                    _ => {}
                }
            }
            _ => unreachable!(),
        }
        if edits.is_empty() {
            return Ok(image.clone());
        }
        let text = crate::edit_bytes(document.text, edits);
        let result = Image::new(text, image.mode);
        self.document(&result)?;
        Ok(result)
    }

    pub fn restore(
        &self,
        before: &Image,
        after: &Image,
        current: &Image,
        owned_only: bool,
    ) -> Result<Image> {
        if !owned_only && current == after {
            return Ok(before.clone());
        }
        if current == before {
            return Ok(current.clone());
        }
        let original = self.document(before)?;
        let installed = self.document(after)?;
        let live = self.document(current)?;
        let previous = original.entry()?;
        let expected = installed.entry()?;
        let present = live.entry()?;
        let original_key = original.container().map(|member| member.name.as_str());
        let installed_key = installed.container().map(|member| member.name.as_str());
        let pending_layout = original_key.is_some()
            && installed_key.is_some()
            && original_key != installed_key
            && live.container().map(|member| member.name.as_str()) == installed_key;
        if present == previous && !pending_layout {
            return Ok(current.clone());
        }
        if present != previous && present != expected {
            return Err("managed entry changed".into());
        }
        let restored = self.edit(
            current,
            previous.as_ref(),
            Put {
                key: original_key,
                keep_empty: original_key.is_some(),
                raw: original
                    .owned()
                    .map(|member| &original.text[member.value.clone()]),
                empty_container: original
                    .container()
                    .filter(|_| {
                        original
                            .servers
                            .as_ref()
                            .is_some_and(|servers| servers.members.is_empty())
                    })
                    .map(|member| &original.text[member.value.clone()]),
            },
        )?;
        if before.bytes.is_none() && self.document(&restored)?.root.members.is_empty() {
            return Ok(Image {
                bytes: None,
                mode: current.mode,
            });
        }
        Ok(restored)
    }
}

impl Object {
    fn insert(&self, text: String) -> (Range<usize>, String) {
        let last = self.members.last();
        let at = last.map_or(self.close, |member| member.value.end);
        (
            at..at,
            if last.is_some() {
                format!(",{text}")
            } else {
                text
            },
        )
    }

    fn remove(&self, index: usize) -> (Range<usize>, String) {
        let member = &self.members[index];
        let range = match member.comma {
            Some(comma) => member.key.start..comma + 1,
            None => {
                index
                    .checked_sub(1)
                    .and_then(|index| self.members[index].comma)
                    .unwrap_or(member.key.start)..member.value.end
            }
        };
        (range, String::new())
    }
}

impl Document {
    fn container(&self) -> Option<&Member> {
        self.container.map(|index| &self.root.members[index])
    }

    fn owned(&self) -> Option<&Member> {
        self.owned
            .and_then(|index| self.servers.as_ref().map(|servers| &servers.members[index]))
    }

    fn entry(&self) -> Result<Option<Value>> {
        self.owned()
            .map(|member| Ok(serde_json::from_str(&self.text[member.value.clone()])?))
            .transpose()
    }
}

fn whitespace(text: &[u8], mut at: usize) -> usize {
    while text
        .get(at)
        .is_some_and(|byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\n'))
    {
        at += 1;
    }
    at
}

fn string_end(text: &[u8], start: usize) -> Result<usize> {
    if text.get(start) != Some(&b'"') {
        return Err("expected a JSON string".into());
    }
    let mut at = start + 1;
    while let Some(byte) = text.get(at) {
        match byte {
            b'\\' => at += 2,
            b'"' => return Ok(at + 1),
            _ => at += 1,
        }
    }
    Err("unterminated JSON string".into())
}

fn value_end(text: &[u8], start: usize) -> Result<usize> {
    match text.get(start) {
        Some(b'"') => string_end(text, start),
        Some(b'{' | b'[') => {
            let mut depth = 0;
            let mut at = start;
            while let Some(byte) = text.get(at) {
                match byte {
                    b'"' => {
                        at = string_end(text, at)?;
                        continue;
                    }
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => {
                        depth -= 1;
                        if depth == 0 {
                            return Ok(at + 1);
                        }
                    }
                    _ => {}
                }
                at += 1;
            }
            Err("unterminated JSON value".into())
        }
        _ => Ok(start
            + text[start..]
                .iter()
                .take_while(|byte| {
                    !byte.is_ascii_whitespace() && !matches!(byte, b',' | b'}' | b']')
                })
                .count()),
    }
}

fn object(text: &str, start: usize) -> Result<Object> {
    let data = text.as_bytes();
    if data.get(start) != Some(&b'{') {
        return Err("expected a JSON object".into());
    }
    let mut at = whitespace(data, start + 1);
    let mut members = Vec::new();
    while data.get(at) != Some(&b'}') {
        let key_start = at;
        let key_end = string_end(data, at)?;
        let value_start = whitespace(data, whitespace(data, key_end) + 1);
        let end = value_end(data, value_start)?;
        let next = whitespace(data, end);
        let comma = (data.get(next) == Some(&b',')).then_some(next);
        members.push(Member {
            name: serde_json::from_str(&text[key_start..key_end])?,
            key: key_start..key_end,
            value: value_start..end,
            comma,
        });
        at = comma.map_or(next, |comma| whitespace(data, comma + 1));
    }
    Ok(Object { close: at, members })
}

fn unique_keys(text: &str, range: Range<usize>) -> Result<()> {
    let data = text.as_bytes();
    let mut at = range.start;
    let mut scopes: Vec<Option<BTreeSet<String>>> = Vec::new();
    while at < range.end {
        match data[at] {
            b'"' => {
                let end = string_end(data, at)?;
                if data.get(whitespace(data, end)) == Some(&b':')
                    && let Some(Some(keys)) = scopes.last_mut()
                    && !keys.insert(serde_json::from_str::<String>(&text[at..end])?)
                {
                    return Err("duplicate key in owned JSON entry".into());
                }
                at = end;
                continue;
            }
            b'{' => scopes.push(Some(BTreeSet::new())),
            b'[' => scopes.push(None),
            b'}' | b']' => {
                scopes.pop();
            }
            _ => {}
        }
        at += 1;
    }
    Ok(())
}

pub(crate) fn patch_root(image: &Image, values: &serde_json::Map<String, Value>) -> Result<Image> {
    if image.bytes.is_none() {
        return Ok(Image::new(
            format!("{}\n", serde_json::to_string_pretty(values)?),
            0o600,
        ));
    }
    let mut text = image.text("{}")?;
    let original = text.clone();
    for (key, desired) in values {
        let _: serde_json::Map<String, Value> = serde_json::from_str(&text)?;
        let root = object(&text, whitespace(text.as_bytes(), 0))?;
        let mut matches = root.members.iter().filter(|member| member.name == *key);
        let owned = matches.next();
        if matches.next().is_some() {
            return Err(format!("duplicate console manifest field {key}").into());
        }
        let edit = if let Some(owned) = owned {
            let actual: Value = serde_json::from_str(&text[owned.value.clone()])?;
            if actual == *desired {
                continue;
            }
            (owned.value.clone(), serde_json::to_string(desired)?)
        } else {
            root.insert(format!(
                "{}:{}",
                serde_json::to_string(key)?,
                serde_json::to_string(desired)?
            ))
        };
        text.replace_range(edit.0, &edit.1);
    }
    if text == original {
        Ok(image.clone())
    } else {
        Ok(Image::new(text, 0o600))
    }
}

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
                return Err(
                    "an identical hook group already exists without a suite receipt".into(),
                );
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
