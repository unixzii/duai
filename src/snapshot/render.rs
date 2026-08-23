use super::{
    DatabaseSummary, DiffChange, DiffEntry, DiffResult, EntryKind, ExploreResult, SnapshotCreated,
    SnapshotEntry, SnapshotList,
};
use crate::ByteFormat;
use anyhow::Result;
use chrono::{DateTime, Utc};
use std::io::Write;

pub fn write_created(
    mut out: impl Write,
    created: &SnapshotCreated,
    format: ByteFormat,
) -> Result<()> {
    writeln!(out, "Snapshot {} saved", created.snapshot_id)?;
    writeln!(out, "Database: {}", created.database)?;
    writeln!(out, "Root: {}", created.root)?;
    writeln!(out, "Created: {}", timestamp(created.created_unix_seconds))?;
    writeln!(
        out,
        "Size: {}",
        format.display(u128::from(created.size_bytes))
    )?;
    writeln!(out, "Entries: {}", created.entries)?;
    writeln!(out, "IO errors: {}", created.io_errors)?;
    Ok(())
}

pub fn write_list(mut out: impl Write, list: &SnapshotList, format: ByteFormat) -> Result<()> {
    write_database(&mut out, &list.database)?;
    writeln!(out, "Snapshots: {}", list.snapshots.len())?;
    writeln!(out)?;
    writeln!(
        out,
        "{:<10} {:<23} {:>14} {:>12} {:>10}",
        "ID", "CREATED", "SIZE", "ENTRIES", "ERRORS"
    )?;
    for snapshot in &list.snapshots {
        writeln!(
            out,
            "{:<10} {:<23} {:>14} {:>12} {:>10}",
            snapshot.id,
            timestamp(snapshot.created_unix_seconds),
            size(format, snapshot.size_bytes),
            snapshot.entries,
            snapshot.io_errors
        )?;
    }
    Ok(())
}

pub fn write_explore(
    mut out: impl Write,
    result: &ExploreResult,
    format: ByteFormat,
) -> Result<()> {
    writeln!(
        out,
        "Showing {} of {} matching entries",
        result.returned_entries, result.matched_entries
    )?;
    writeln!(out)?;
    write_entry_header(&mut out)?;
    for entry in &result.entries {
        write_entry(&mut out, entry, format)?;
    }
    Ok(())
}

pub fn write_diff(mut out: impl Write, result: &DiffResult, format: ByteFormat) -> Result<()> {
    write_database(&mut out, &result.database)?;
    writeln!(
        out,
        "Comparing snapshot {} ({}) -> {} ({})",
        result.from_snapshot.id,
        timestamp(result.from_snapshot.created_unix_seconds),
        result.to_snapshot.id,
        timestamp(result.to_snapshot.created_unix_seconds)
    )?;
    writeln!(
        out,
        "Target: {}  before={}  after={}  change={}",
        result.target.path,
        optional_size(format, result.target.size_before_bytes),
        optional_size(format, result.target.size_after_bytes),
        signed_size(format, result.target.size_delta_bytes)
    )?;
    writeln!(
        out,
        "Showing {} of {} matching entries",
        result.returned_entries, result.matched_entries
    )?;
    writeln!(out)?;
    writeln!(
        out,
        "{:<10} {:<10} {:>14} {:>14} {:>14}  PATH",
        "CHANGE", "KIND", "DELTA", "BEFORE", "AFTER"
    )?;
    for entry in &result.entries {
        writeln!(
            out,
            "{:<10} {:<10} {:>14} {:>14} {:>14}  {}",
            change_name(entry.change),
            diff_kind(entry),
            signed_size(format, entry.size_delta_bytes),
            optional_size(format, entry.size_before_bytes),
            optional_size(format, entry.size_after_bytes),
            entry.path
        )?;
    }
    Ok(())
}

fn write_database(out: &mut impl Write, database: &DatabaseSummary) -> Result<()> {
    writeln!(out, "Root: {}", database.root)?;
    writeln!(
        out,
        "Size mode: {}",
        if database.apparent_size {
            "apparent"
        } else {
            "disk usage"
        }
    )?;
    Ok(())
}

fn write_entry_header(out: &mut impl Write) -> Result<()> {
    writeln!(
        out,
        "{:>14} {:>12} {:<23}  PATH",
        "SIZE", "ENTRIES", "MODIFIED"
    )?;
    Ok(())
}

fn write_entry(out: &mut impl Write, entry: &SnapshotEntry, format: ByteFormat) -> Result<()> {
    writeln!(
        out,
        "{:>14} {:>12} {:<23}  {}{}",
        size(format, entry.size_bytes),
        entry_type(entry),
        entry
            .modified_unix_seconds
            .map(timestamp)
            .unwrap_or_else(|| "unknown".to_owned()),
        entry_name(&entry.path),
        if entry.metadata_error {
            "  <metadata error>"
        } else {
            ""
        }
    )?;
    Ok(())
}

fn entry_type(entry: &SnapshotEntry) -> String {
    match entry.kind {
        EntryKind::Directory => entry.entry_count.saturating_sub(1).to_string(),
        EntryKind::File => "FILE".to_owned(),
        EntryKind::Symlink => "SYMLINK".to_owned(),
        EntryKind::Other => "OTHER".to_owned(),
    }
}

fn entry_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn timestamp(seconds: i64) -> String {
    DateTime::<Utc>::from_timestamp(seconds, 0)
        .map(|value| value.format("%Y-%m-%d %H:%M:%S UTC").to_string())
        .unwrap_or_else(|| seconds.to_string())
}

fn size(format: ByteFormat, bytes: u64) -> String {
    format.display(u128::from(bytes)).to_string()
}

fn optional_size(format: ByteFormat, bytes: Option<u64>) -> String {
    bytes
        .map(|value| size(format, value))
        .unwrap_or_else(|| "-".to_owned())
}

fn signed_size(format: ByteFormat, bytes: i64) -> String {
    if bytes > 0 {
        format!("+{}", format.display(bytes as u128))
    } else if bytes < 0 {
        format!("-{}", format.display(u128::from(bytes.unsigned_abs())))
    } else {
        format.display(0).to_string()
    }
}

fn kind_name(kind: EntryKind) -> &'static str {
    match kind {
        EntryKind::Directory => "directory",
        EntryKind::File => "file",
        EntryKind::Symlink => "symlink",
        EntryKind::Other => "other",
    }
}

#[cfg(test)]
mod tests {
    use super::{entry_name, entry_type};
    use crate::snapshot::{EntryKind, SnapshotEntry};

    #[test]
    fn displays_only_the_entry_name() {
        assert_eq!(entry_name("Library/Containers/example"), "example");
        assert_eq!(entry_name("top-level"), "top-level");
    }

    #[test]
    fn displays_descendant_count_or_entry_type() {
        let mut entry = SnapshotEntry {
            path: "directory".to_owned(),
            kind: EntryKind::Directory,
            size_bytes: 10,
            own_size_bytes: 0,
            modified_unix_seconds: None,
            entry_count: 4,
            metadata_error: false,
        };
        assert_eq!(entry_type(&entry), "3");

        entry.kind = EntryKind::File;
        assert_eq!(entry_type(&entry), "FILE");
    }
}

fn change_name(change: DiffChange) -> &'static str {
    match change {
        DiffChange::Added => "added",
        DiffChange::Removed => "removed",
        DiffChange::Modified => "modified",
        DiffChange::Unchanged => "unchanged",
    }
}

fn diff_kind(entry: &DiffEntry) -> &'static str {
    entry
        .kind_after
        .or(entry.kind_before)
        .map(kind_name)
        .unwrap_or("unknown")
}
