use super::{
    database::{self, database_u64},
    DiffChange, DiffEntry, DiffOptions, DiffResult, DiffSort, EntryKind, ExploreOptions,
    ExploreResult, ExploreSort, SnapshotEntry, SnapshotList,
};
use anyhow::{bail, Context, Result};
use rusqlite::{Connection, OptionalExtension, Row};
use std::{
    cmp::Ordering,
    path::{Component, Path},
};

#[derive(Debug, Clone, PartialEq, Eq)]
struct Observation {
    kind: EntryKind,
    size_bytes: u64,
    own_size_bytes: u64,
    modified_unix_seconds: Option<i64>,
    entry_count: u64,
    metadata_error: bool,
}

pub fn list(path: &Path) -> Result<SnapshotList> {
    let connection = database::open_readonly(path)?;
    Ok(SnapshotList {
        database: database::load_config(&connection)?.summary(),
        snapshots: database::all_snapshots(&connection)?,
    })
}

pub fn explore(path: &Path, options: ExploreOptions<'_>) -> Result<ExploreResult> {
    let connection = database::open_readonly(path)?;
    let database = database::load_config(&connection)?.summary();
    let snapshot = match options.snapshot_id {
        Some(id) => database::snapshot_by_id(&connection, id)?,
        None => database::latest_snapshot(&connection)?,
    };
    let query_path = normalize_query_path(options.path)?;
    let target_path_id = path_id(&connection, &query_path)?;
    let target = snapshot_entry(&connection, snapshot.id, target_path_id, &query_path)?
        .with_context(|| {
            format!(
                "Path '{query_path}' is not present in snapshot ID {}",
                snapshot.id
            )
        })?;

    let mut statement = connection.prepare(
        "SELECT paths.name, entries.kind, entries.size_bytes, entries.own_size_bytes,
                entries.modified_unix_seconds, entries.entry_count, entries.metadata_error
         FROM paths
         CROSS JOIN entries ON entries.snapshot_id = ?1 AND entries.path_id = paths.id
         WHERE paths.parent_id = ?2",
    )?;
    let mut rows = statement.query((snapshot.id, target_path_id))?;
    let mut entries = Vec::new();
    while let Some(row) = rows.next()? {
        let name: String = row.get(0)?;
        let entry = map_snapshot_entry(row, 1, join_path(&query_path, &name))?;
        if u128::from(entry.size_bytes) >= options.min_size
            && kind_matches(options.kind, entry.kind)
        {
            entries.push(entry);
        }
    }
    sort_explore_entries(&mut entries, options.sort, options.reverse);
    let matched_entries = entries.len();
    truncate(&mut entries, options.limit);

    Ok(ExploreResult {
        database,
        snapshot,
        target,
        matched_entries,
        returned_entries: entries.len(),
        entries,
    })
}

pub fn diff(path: &Path, options: DiffOptions<'_>) -> Result<DiffResult> {
    let connection = database::open_readonly(path)?;
    let database = database::load_config(&connection)?.summary();
    let to_snapshot = match options.to_snapshot_id {
        Some(id) => database::snapshot_by_id(&connection, id)?,
        None => database::latest_snapshot(&connection)?,
    };
    let from_snapshot = match options.from_snapshot_id {
        Some(id) => database::snapshot_by_id(&connection, id)?,
        None => database::previous_snapshot(&connection, to_snapshot.id)?,
    };
    if from_snapshot.id >= to_snapshot.id {
        bail!(
            "The from snapshot ({}) must be older than the to snapshot ({})",
            from_snapshot.id,
            to_snapshot.id
        );
    }

    let query_path = normalize_query_path(options.path)?;
    let target_path_id = path_id(&connection, &query_path)?;
    let target = diff_entry(
        &connection,
        target_path_id,
        from_snapshot.id,
        to_snapshot.id,
        &query_path,
    )?
    .with_context(|| {
        format!(
            "Path '{query_path}' is not present in snapshots {} or {}",
            from_snapshot.id, to_snapshot.id
        )
    })?;

    let mut statement = connection.prepare(
        "SELECT paths.name,
                before_entry.kind, before_entry.size_bytes, before_entry.own_size_bytes,
                before_entry.modified_unix_seconds, before_entry.entry_count,
                before_entry.metadata_error,
                after_entry.kind, after_entry.size_bytes, after_entry.own_size_bytes,
                after_entry.modified_unix_seconds, after_entry.entry_count,
                after_entry.metadata_error
         FROM paths
        LEFT JOIN entries AS before_entry
          ON before_entry.snapshot_id = ?1 AND before_entry.path_id = paths.id
        LEFT JOIN entries AS after_entry
          ON after_entry.snapshot_id = ?2 AND after_entry.path_id = paths.id
         WHERE paths.parent_id = ?3
           AND (before_entry.path_id IS NOT NULL OR after_entry.path_id IS NOT NULL)",
    )?;
    let mut rows = statement.query((from_snapshot.id, to_snapshot.id, target_path_id))?;
    let mut entries = Vec::new();
    while let Some(row) = rows.next()? {
        let name: String = row.get(0)?;
        let entry = map_diff_entry(row, 1, join_path(&query_path, &name))?;
        let kind = entry
            .kind_after
            .or(entry.kind_before)
            .context("Diff entry kind is missing")?;
        if u128::from(entry.size_delta_bytes.unsigned_abs()) >= options.min_change
            && kind_matches(options.kind, kind)
        {
            entries.push(entry);
        }
    }
    sort_diff_entries(&mut entries, options.sort, options.reverse);
    let matched_entries = entries.len();
    truncate(&mut entries, options.limit);

    Ok(DiffResult {
        database,
        from_snapshot,
        to_snapshot,
        target,
        matched_entries,
        returned_entries: entries.len(),
        entries,
    })
}

fn snapshot_entry(
    connection: &Connection,
    snapshot_id: i64,
    path_id: i64,
    path: &str,
) -> Result<Option<SnapshotEntry>> {
    let mut statement = connection.prepare(
        "SELECT entries.kind, entries.size_bytes, entries.own_size_bytes,
                entries.modified_unix_seconds, entries.entry_count, entries.metadata_error
         FROM entries
         WHERE entries.snapshot_id = ?1 AND entries.path_id = ?2",
    )?;
    let mut rows = statement.query((snapshot_id, path_id))?;
    rows.next()?
        .map(|row| map_snapshot_entry(row, 0, path.to_owned()))
        .transpose()
}

fn diff_entry(
    connection: &Connection,
    path_id: i64,
    from_snapshot_id: i64,
    to_snapshot_id: i64,
    path: &str,
) -> Result<Option<DiffEntry>> {
    let mut statement = connection.prepare(
        "SELECT before_entry.kind, before_entry.size_bytes, before_entry.own_size_bytes,
                before_entry.modified_unix_seconds, before_entry.entry_count,
                before_entry.metadata_error,
                after_entry.kind, after_entry.size_bytes, after_entry.own_size_bytes,
                after_entry.modified_unix_seconds, after_entry.entry_count,
                after_entry.metadata_error
         FROM paths
         LEFT JOIN entries AS before_entry
           ON before_entry.snapshot_id = ?1 AND before_entry.path_id = paths.id
         LEFT JOIN entries AS after_entry
           ON after_entry.snapshot_id = ?2 AND after_entry.path_id = paths.id
         WHERE paths.id = ?3
           AND (before_entry.path_id IS NOT NULL OR after_entry.path_id IS NOT NULL)",
    )?;
    let mut rows = statement.query((from_snapshot_id, to_snapshot_id, path_id))?;
    rows.next()?
        .map(|row| map_diff_entry(row, 0, path.to_owned()))
        .transpose()
}

fn map_snapshot_entry(row: &Row<'_>, start: usize, path: String) -> Result<SnapshotEntry> {
    Ok(SnapshotEntry {
        path,
        kind: database_kind(row, start)?.context("Snapshot entry kind is missing")?,
        size_bytes: database_u64(row, start + 1)?,
        own_size_bytes: database_u64(row, start + 2)?,
        modified_unix_seconds: row.get(start + 3)?,
        entry_count: database_u64(row, start + 4)?,
        metadata_error: row.get(start + 5)?,
    })
}

fn map_diff_entry(row: &Row<'_>, start: usize, path: String) -> Result<DiffEntry> {
    let before = observation(row, start)?;
    let after = observation(row, start + 6)?;
    let change = match (&before, &after) {
        (None, Some(_)) => DiffChange::Added,
        (Some(_), None) => DiffChange::Removed,
        (Some(before), Some(after)) if before == after => DiffChange::Unchanged,
        (Some(_), Some(_)) => DiffChange::Modified,
        (None, None) => bail!("Diff row does not exist in either snapshot"),
    };
    let size_delta_bytes = difference(
        before.as_ref().map(|entry| entry.size_bytes),
        after.as_ref().map(|entry| entry.size_bytes),
    )?;
    let own_size_delta_bytes = difference(
        before.as_ref().map(|entry| entry.own_size_bytes),
        after.as_ref().map(|entry| entry.own_size_bytes),
    )?;
    Ok(DiffEntry {
        path,
        change,
        kind_before: before.as_ref().map(|entry| entry.kind),
        kind_after: after.as_ref().map(|entry| entry.kind),
        size_before_bytes: before.as_ref().map(|entry| entry.size_bytes),
        size_after_bytes: after.as_ref().map(|entry| entry.size_bytes),
        size_delta_bytes,
        own_size_before_bytes: before.as_ref().map(|entry| entry.own_size_bytes),
        own_size_after_bytes: after.as_ref().map(|entry| entry.own_size_bytes),
        own_size_delta_bytes,
        modified_before_unix_seconds: before
            .as_ref()
            .and_then(|entry| entry.modified_unix_seconds),
        modified_after_unix_seconds: after.as_ref().and_then(|entry| entry.modified_unix_seconds),
        entry_count_before: before.as_ref().map(|entry| entry.entry_count),
        entry_count_after: after.as_ref().map(|entry| entry.entry_count),
        metadata_error_before: before.as_ref().map(|entry| entry.metadata_error),
        metadata_error_after: after.as_ref().map(|entry| entry.metadata_error),
    })
}

fn observation(row: &Row<'_>, start: usize) -> Result<Option<Observation>> {
    let kind = database_kind(row, start)?;
    let Some(kind) = kind else {
        return Ok(None);
    };
    Ok(Some(Observation {
        kind,
        size_bytes: database_optional_u64(row, start + 1)?
            .context("Snapshot observation size is missing")?,
        own_size_bytes: database_optional_u64(row, start + 2)?
            .context("Snapshot observation own size is missing")?,
        modified_unix_seconds: row.get(start + 3)?,
        entry_count: database_optional_u64(row, start + 4)?
            .context("Snapshot observation entry count is missing")?,
        metadata_error: row
            .get::<_, Option<bool>>(start + 5)?
            .context("Snapshot observation metadata state is missing")?,
    }))
}

fn database_kind(row: &Row<'_>, index: usize) -> Result<Option<EntryKind>> {
    row.get::<_, Option<i64>>(index)?
        .map(EntryKind::from_database)
        .transpose()
}

fn database_optional_u64(row: &Row<'_>, index: usize) -> Result<Option<u64>> {
    row.get::<_, Option<i64>>(index)?
        .map(|value| u64::try_from(value).map_err(Into::into))
        .transpose()
}

fn path_id(connection: &Connection, path: &str) -> Result<i64> {
    let mut path_id = database::ROOT_PATH_ID;
    if path == "." {
        return Ok(path_id);
    }
    let mut statement =
        connection.prepare("SELECT id FROM paths WHERE parent_id = ?1 AND name = ?2")?;
    for component in path.split('/') {
        path_id = statement
            .query_row((path_id, component), |row| row.get(0))
            .optional()?
            .with_context(|| format!("Path is not present in the snapshot database: '{path}'"))?;
    }
    Ok(path_id)
}

fn difference(before: Option<u64>, after: Option<u64>) -> Result<i64> {
    let before = i128::from(before.unwrap_or(0));
    let after = i128::from(after.unwrap_or(0));
    i64::try_from(after - before).context("Snapshot size delta exceeds output limits")
}

fn kind_matches(filter: super::ExploreKind, kind: EntryKind) -> bool {
    matches!(filter, super::ExploreKind::All)
        || matches!(
            (filter, kind),
            (super::ExploreKind::Directory, EntryKind::Directory)
                | (super::ExploreKind::File, EntryKind::File)
                | (super::ExploreKind::Symlink, EntryKind::Symlink)
                | (super::ExploreKind::Other, EntryKind::Other)
        )
}

fn join_path(parent: &str, name: &str) -> String {
    if parent == "." {
        name.to_owned()
    } else {
        format!("{parent}/{name}")
    }
}

fn truncate<T>(entries: &mut Vec<T>, limit: usize) {
    if limit != 0 {
        entries.truncate(limit);
    }
}

fn sort_explore_entries(entries: &mut [SnapshotEntry], sort: ExploreSort, reverse: bool) {
    entries.sort_by(|left, right| match (sort, reverse) {
        (ExploreSort::Size, false) => right
            .size_bytes
            .cmp(&left.size_bytes)
            .then_with(|| left.path.cmp(&right.path)),
        (ExploreSort::Size, true) => left
            .size_bytes
            .cmp(&right.size_bytes)
            .then_with(|| right.path.cmp(&left.path)),
        (ExploreSort::Modified, false) => modified_order(
            left.modified_unix_seconds,
            right.modified_unix_seconds,
            false,
        )
        .then_with(|| left.path.cmp(&right.path)),
        (ExploreSort::Modified, true) => modified_order(
            left.modified_unix_seconds,
            right.modified_unix_seconds,
            true,
        )
        .then_with(|| right.path.cmp(&left.path)),
        (ExploreSort::Name, false) => left.path.cmp(&right.path),
        (ExploreSort::Name, true) => right.path.cmp(&left.path),
    });
}

fn modified_order(left: Option<i64>, right: Option<i64>, ascending: bool) -> Ordering {
    match (left, right) {
        (Some(left), Some(right)) if ascending => left.cmp(&right),
        (Some(left), Some(right)) => right.cmp(&left),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

fn sort_diff_entries(entries: &mut [DiffEntry], sort: DiffSort, reverse: bool) {
    entries.sort_by(|left, right| {
        let ordering = match sort {
            DiffSort::Change => right.size_delta_bytes.cmp(&left.size_delta_bytes),
            DiffSort::Before => right
                .size_before_bytes
                .unwrap_or(0)
                .cmp(&left.size_before_bytes.unwrap_or(0)),
            DiffSort::After => right
                .size_after_bytes
                .unwrap_or(0)
                .cmp(&left.size_after_bytes.unwrap_or(0)),
            DiffSort::Name => left.path.cmp(&right.path),
        }
        .then_with(|| left.path.cmp(&right.path));
        if reverse {
            ordering.reverse()
        } else {
            ordering
        }
    });
}

fn normalize_query_path(path: &str) -> Result<String> {
    let path = Path::new(path);
    let mut components = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(value) => components.push(value.to_string_lossy().into_owned()),
            Component::ParentDir => bail!("Snapshot paths cannot contain '..'"),
            Component::RootDir | Component::Prefix(_) => {
                bail!("Snapshot paths must be relative to the snapshot root")
            }
        }
    }
    Ok(if components.is_empty() {
        ".".to_owned()
    } else {
        components.join("/")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &str, size_bytes: u64, modified: Option<i64>) -> SnapshotEntry {
        SnapshotEntry {
            path: path.to_owned(),
            kind: EntryKind::File,
            size_bytes,
            own_size_bytes: size_bytes,
            modified_unix_seconds: modified,
            entry_count: 1,
            metadata_error: false,
        }
    }

    #[test]
    fn normalizes_relative_snapshot_paths() {
        assert_eq!(normalize_query_path("./cache/data").unwrap(), "cache/data");
        assert_eq!(normalize_query_path("").unwrap(), ".");
        assert!(normalize_query_path("../cache").is_err());
    }

    #[test]
    fn computes_signed_size_differences() {
        assert_eq!(difference(Some(10), Some(25)).unwrap(), 15);
        assert_eq!(difference(Some(25), None).unwrap(), -25);
        assert_eq!(difference(None, Some(25)).unwrap(), 25);
    }

    #[test]
    fn sorts_direct_children_in_memory() {
        let mut entries = vec![
            entry("a", 10, None),
            entry("b", 20, Some(5)),
            entry("c", 20, Some(10)),
        ];

        sort_explore_entries(&mut entries, ExploreSort::Size, false);
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.path.as_str())
                .collect::<Vec<_>>(),
            ["b", "c", "a"]
        );

        sort_explore_entries(&mut entries, ExploreSort::Modified, true);
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.path.as_str())
                .collect::<Vec<_>>(),
            ["b", "c", "a"]
        );
    }
}
