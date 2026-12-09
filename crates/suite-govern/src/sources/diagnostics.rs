use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use std::collections::BTreeMap;

const OTHER: &str = "<other>";
const MAX_NAMES: usize = 64;

#[derive(Default, Serialize)]
pub(crate) struct SourceDiagnostics {
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub ignored_types: BTreeMap<String, i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub missing_rollouts: Option<i64>,
}

impl SourceDiagnostics {
    pub fn load(db: &Connection, source: &str) -> rusqlite::Result<Self> {
        let ignored_types = db
            .prepare_cached("SELECT name,count FROM source_ignored WHERE source=?1")?
            .query_map([source], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let missing_rollouts = db
            .query_row(
                "SELECT count FROM source_missing_rollouts WHERE source=?1",
                [source],
                |row| row.get(0),
            )
            .optional()?;
        Ok(Self {
            ignored_types,
            missing_rollouts,
        })
    }

    pub fn ignore(&mut self, name: &str) {
        let valid = !name.is_empty()
            && name.len() <= 64
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'));
        let names = self.ignored_types.len() - usize::from(self.ignored_types.contains_key(OTHER));
        let key = if valid && (names < MAX_NAMES || self.ignored_types.contains_key(name)) {
            name
        } else {
            OTHER
        };
        if let Some(count) = self.ignored_types.get_mut(key) {
            *count = count.saturating_add(1);
        } else {
            self.ignored_types.insert(key.to_owned(), 1);
        }
    }

    pub fn save(&self, db: &Connection, source: &str) -> rusqlite::Result<()> {
        if !self.ignored_types.is_empty() {
            let mut insert = db.prepare_cached(
                "INSERT INTO source_ignored VALUES (?1,?2,?3)
                 ON CONFLICT(source,name) DO UPDATE SET count=excluded.count
                 WHERE count!=excluded.count",
            )?;
            for (name, count) in &self.ignored_types {
                insert.execute(params![source, name, count])?;
            }
        }
        if let Some(count) = self.missing_rollouts {
            db.execute(
                "INSERT INTO source_missing_rollouts VALUES (?1,?2)
                 ON CONFLICT(source) DO UPDATE SET count=excluded.count
                 WHERE count!=excluded.count",
                params![source, count],
            )?;
        }
        Ok(())
    }
}
