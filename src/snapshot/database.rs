use super::{DatabaseSummary, SnapshotSummary};
use crate::WalkOptions;
use anyhow::{bail, Context, Result};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use std::{path::Path, time::Duration};

pub const SCHEMA_VERSION: i64 = 3;
pub const ROOT_PATH_ID: i64 = 1;
const APPLICATION_ID: i64 = 1_146_437_937;

const SCHEMA: &str = r#"
PRAGMA application_id = 1146437937;
PRAGMA user_version = 3;
PRAGMA foreign_keys = ON;

CREATE TABLE database_info (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    root TEXT NOT NULL,
    apparent_size INTEGER NOT NULL CHECK (apparent_size IN (0, 1)),
    count_hard_links INTEGER NOT NULL CHECK (count_hard_links IN (0, 1)),
    cross_filesystems INTEGER NOT NULL CHECK (cross_filesystems IN (0, 1))
);

CREATE TABLE ignored_dirs (
    path TEXT PRIMARY KEY
) WITHOUT ROWID;

CREATE TABLE snapshots (
    id INTEGER PRIMARY KEY,
    created_unix_seconds INTEGER NOT NULL,
    entry_count INTEGER NOT NULL CHECK (entry_count >= 0),
    total_size_bytes INTEGER NOT NULL CHECK (total_size_bytes >= 0),
    io_errors INTEGER NOT NULL CHECK (io_errors >= 0)
);

CREATE TABLE paths (
    id INTEGER PRIMARY KEY,
    parent_id INTEGER REFERENCES paths(id),
    name TEXT NOT NULL,
    CHECK (
        (id = 1 AND parent_id IS NULL AND name = '') OR
        (id != 1 AND parent_id IS NOT NULL AND name != '')
    )
);

CREATE UNIQUE INDEX paths_parent_name ON paths(parent_id, name);

INSERT INTO paths (id, parent_id, name) VALUES (1, NULL, '');

CREATE TABLE entries (
    snapshot_id INTEGER NOT NULL REFERENCES snapshots(id) ON DELETE CASCADE,
    path_id INTEGER NOT NULL REFERENCES paths(id),
    kind INTEGER NOT NULL CHECK (kind BETWEEN 0 AND 3),
    size_bytes INTEGER NOT NULL CHECK (size_bytes >= 0),
    own_size_bytes INTEGER NOT NULL CHECK (own_size_bytes >= 0),
    modified_unix_seconds INTEGER,
    entry_count INTEGER NOT NULL CHECK (entry_count >= 1),
    metadata_error INTEGER NOT NULL CHECK (metadata_error IN (0, 1)),
    PRIMARY KEY (snapshot_id, path_id)
) WITHOUT ROWID;

"#;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatabaseConfig {
    pub root: String,
    pub apparent_size: bool,
    pub count_hard_links: bool,
    pub cross_filesystems: bool,
    pub ignore_dirs: Vec<String>,
}

impl DatabaseConfig {
    pub fn from_walk_options(root: &Path, options: &WalkOptions) -> Self {
        Self {
            root: root.to_string_lossy().into_owned(),
            apparent_size: options.apparent_size,
            count_hard_links: options.count_hard_links,
            cross_filesystems: options.cross_filesystems,
            ignore_dirs: options
                .ignore_dirs
                .iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect(),
        }
    }

    pub fn summary(&self) -> DatabaseSummary {
        DatabaseSummary {
            schema_version: SCHEMA_VERSION,
            root: self.root.clone(),
            apparent_size: self.apparent_size,
            count_hard_links: self.count_hard_links,
            cross_filesystems: self.cross_filesystems,
            ignore_dirs: self.ignore_dirs.clone(),
        }
    }
}

pub fn initialize(connection: &mut Connection, config: &DatabaseConfig) -> Result<()> {
    connection.execute_batch(SCHEMA)?;
    let transaction = connection.transaction()?;
    transaction.execute(
        "INSERT INTO database_info (
            id, root, apparent_size, count_hard_links, cross_filesystems
        ) VALUES (1, ?1, ?2, ?3, ?4)",
        (
            &config.root,
            config.apparent_size,
            config.count_hard_links,
            config.cross_filesystems,
        ),
    )?;
    {
        let mut insert = transaction.prepare("INSERT INTO ignored_dirs (path) VALUES (?1)")?;
        for path in &config.ignore_dirs {
            insert.execute([path])?;
        }
    }
    transaction.commit()?;
    Ok(())
}

pub fn open_new(path: &Path) -> Result<Connection> {
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("Could not create snapshot database '{}':", path.display()))?;
    configure_connection(&connection)?;
    Ok(connection)
}

pub fn open_readonly(path: &Path) -> Result<Connection> {
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("Could not open snapshot database '{}':", path.display()))?;
    configure_connection(&connection)?;
    validate(&connection, path)?;
    Ok(connection)
}

pub fn open_writable(path: &Path) -> Result<Connection> {
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("Could not open snapshot database '{}':", path.display()))?;
    configure_connection(&connection)?;
    validate(&connection, path)?;
    Ok(connection)
}

pub fn load_config(connection: &Connection) -> Result<DatabaseConfig> {
    let mut config = connection.query_row(
        "SELECT root, apparent_size, count_hard_links, cross_filesystems
         FROM database_info WHERE id = 1",
        [],
        |row| {
            Ok(DatabaseConfig {
                root: row.get(0)?,
                apparent_size: row.get(1)?,
                count_hard_links: row.get(2)?,
                cross_filesystems: row.get(3)?,
                ignore_dirs: Vec::new(),
            })
        },
    )?;
    config.ignore_dirs = connection
        .prepare("SELECT path FROM ignored_dirs ORDER BY path")?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(config)
}

pub fn snapshot_by_id(connection: &Connection, id: i64) -> Result<SnapshotSummary> {
    connection
        .query_row(
            "SELECT id, created_unix_seconds, entry_count, total_size_bytes, io_errors
             FROM snapshots WHERE id = ?1",
            [id],
            map_snapshot_summary,
        )
        .optional()?
        .with_context(|| format!("Snapshot ID {id} is not present in the database"))
}

pub fn latest_snapshot(connection: &Connection) -> Result<SnapshotSummary> {
    connection
        .query_row(
            "SELECT id, created_unix_seconds, entry_count, total_size_bytes, io_errors
             FROM snapshots ORDER BY id DESC LIMIT 1",
            [],
            map_snapshot_summary,
        )
        .optional()?
        .context("Snapshot database does not contain any snapshots")
}

pub fn previous_snapshot(connection: &Connection, before_id: i64) -> Result<SnapshotSummary> {
    connection
        .query_row(
            "SELECT id, created_unix_seconds, entry_count, total_size_bytes, io_errors
             FROM snapshots WHERE id < ?1 ORDER BY id DESC LIMIT 1",
            [before_id],
            map_snapshot_summary,
        )
        .optional()?
        .with_context(|| format!("Snapshot ID {before_id} has no previous snapshot"))
}

pub fn all_snapshots(connection: &Connection) -> Result<Vec<SnapshotSummary>> {
    connection
        .prepare(
            "SELECT id, created_unix_seconds, entry_count, total_size_bytes, io_errors
             FROM snapshots ORDER BY id DESC",
        )?
        .query_map([], map_snapshot_summary)?
        .collect::<rusqlite::Result<_>>()
        .map_err(Into::into)
}

fn configure_connection(connection: &Connection) -> Result<()> {
    connection.busy_timeout(Duration::from_secs(5))?;
    connection.execute_batch("PRAGMA foreign_keys = ON;")?;
    Ok(())
}

fn validate(connection: &Connection, path: &Path) -> Result<()> {
    let application_id: i64 =
        connection.query_row("PRAGMA application_id", [], |row| row.get(0))?;
    if application_id != APPLICATION_ID {
        bail!(
            "'{}' is not a dua snapshot database (application ID mismatch)",
            path.display()
        );
    }
    let version: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version != SCHEMA_VERSION {
        bail!("Unsupported snapshot schema version {version} (expected {SCHEMA_VERSION})");
    }
    Ok(())
}

fn map_snapshot_summary(row: &rusqlite::Row<'_>) -> rusqlite::Result<SnapshotSummary> {
    Ok(SnapshotSummary {
        id: row.get(0)?,
        created_unix_seconds: row.get(1)?,
        entries: database_u64(row, 2)?,
        size_bytes: database_u64(row, 3)?,
        io_errors: database_u64(row, 4)?,
    })
}

pub fn database_u64(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<u64> {
    let value: i64 = row.get(index)?;
    u64::try_from(value).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Integer,
            Box::new(error),
        )
    })
}
