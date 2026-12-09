use crate::GovernError;
use rusqlite::{Connection, OpenFlags};
use std::{fs, os::unix::fs::DirBuilderExt, path::Path, time::Duration};

pub struct Ledger(pub(crate) Connection);

impl Ledger {
    pub fn open_for_plan(home: &Path) -> Result<Self, GovernError> {
        let dir = home.join("govern");
        if !fs::symlink_metadata(&dir).is_ok_and(|metadata| metadata.is_dir()) {
            return Err(GovernError("govern ledger directory is unavailable"));
        }
        let dir = dir
            .canonicalize()
            .map_err(|_| GovernError("govern ledger directory is unavailable"))?;
        let connection = Connection::open_with_flags(
            dir.join("ledger.db"),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        connection.busy_timeout(Duration::from_millis(25))?;
        Ok(Self(connection))
    }

    pub fn open(home: &Path) -> Result<Self, GovernError> {
        let dir = home.join("govern");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .map_err(|_| {
                GovernError("govern ledger open failed: check suite home directory permissions")
            })?;
        if !fs::symlink_metadata(&dir).is_ok_and(|metadata| metadata.is_dir()) {
            return Err(GovernError(
                "govern ledger open failed: check that govern is a real directory",
            ));
        }
        // Resolve ancestor aliases such as macOS /var while keeping NOFOLLOW
        // on the database file itself.
        let home = home.canonicalize().map_err(|_| {
            GovernError("govern ledger open failed: check suite home directory permissions")
        })?;
        let connection = Connection::open_with_flags(
            home.join("govern/ledger.db"),
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        connection.busy_timeout(Duration::from_secs(2))?;
        connection.execute_batch(
            "BEGIN;
             CREATE TABLE IF NOT EXISTS source (
                 key TEXT PRIMARY KEY, kind TEXT NOT NULL, label TEXT NOT NULL,
                 state TEXT NOT NULL, cause TEXT, position INTEGER NOT NULL,
                 fingerprint TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS source_ignored (
                 source TEXT NOT NULL, name TEXT NOT NULL, count INTEGER NOT NULL,
                 PRIMARY KEY(source,name)
             );
             CREATE TABLE IF NOT EXISTS source_missing_rollouts (
                 source TEXT PRIMARY KEY, count INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS cursor (
                 source TEXT NOT NULL, session TEXT NOT NULL, position INTEGER NOT NULL,
                 fingerprint TEXT NOT NULL, PRIMARY KEY(source,session)
             );
             CREATE TABLE IF NOT EXISTS calls (
                 key TEXT NOT NULL, event TEXT NOT NULL, at INTEGER NOT NULL,
                 tool TEXT NOT NULL, account TEXT NOT NULL, repo TEXT NOT NULL,
                 session TEXT NOT NULL, input INTEGER NOT NULL, cache_read INTEGER NOT NULL,
                 cache_write INTEGER NOT NULL, output INTEGER NOT NULL, context INTEGER NOT NULL,
                 cost REAL, PRIMARY KEY(key, event)
             );
             CREATE INDEX IF NOT EXISTS calls_session ON calls(tool, account, session, at);
             CREATE TABLE IF NOT EXISTS quota (
                 key TEXT NOT NULL, tool TEXT NOT NULL, account TEXT NOT NULL, window TEXT NOT NULL,
                 at INTEGER NOT NULL, reset INTEGER NOT NULL, duration INTEGER NOT NULL, used REAL NOT NULL,
                 PRIMARY KEY(key, tool, account, window)
             );
             CREATE TABLE IF NOT EXISTS credit (
                 key TEXT NOT NULL, account TEXT NOT NULL, balance REAL NOT NULL,
                 cap REAL, expires INTEGER NOT NULL, PRIMARY KEY(key, account, expires)
             );
             CREATE TABLE IF NOT EXISTS health (
                 key TEXT NOT NULL, alias TEXT NOT NULL, reachable INTEGER NOT NULL,
                 answers INTEGER, PRIMARY KEY(key, alias)
             );
             COMMIT;",
        )
        .map_err(|error| GovernError::sqlite(error, "govern ledger schema failed: check database integrity"))?;
        Ok(Self(connection))
    }
}
