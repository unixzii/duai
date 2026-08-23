use crate::{WalkOptions, WalkResult};
use anyhow::Result;
use std::path::Path;

mod capture;
mod database;
mod query;
mod render;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    Directory,
    File,
    Symlink,
    Other,
}

impl EntryKind {
    pub(super) fn from_database(value: i64) -> Result<Self> {
        match value {
            0 => Ok(Self::Directory),
            1 => Ok(Self::File),
            2 => Ok(Self::Symlink),
            3 => Ok(Self::Other),
            _ => anyhow::bail!("Snapshot contains an unknown entry kind: {value}"),
        }
    }

    pub(super) fn database_value(self) -> i64 {
        match self {
            Self::Directory => 0,
            Self::File => 1,
            Self::Symlink => 2,
            Self::Other => 3,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotEntry {
    pub path: String,
    pub kind: EntryKind,
    pub size_bytes: u64,
    pub own_size_bytes: u64,
    pub modified_unix_seconds: Option<i64>,
    pub entry_count: u64,
    pub metadata_error: bool,
}

#[derive(Debug)]
pub struct SnapshotCreated {
    pub database: String,
    pub root: String,
    pub snapshot_id: i64,
    pub created_unix_seconds: i64,
    pub entries: u64,
    pub size_bytes: u64,
    pub io_errors: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotSummary {
    pub id: i64,
    pub created_unix_seconds: i64,
    pub entries: u64,
    pub size_bytes: u64,
    pub io_errors: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatabaseSummary {
    pub schema_version: i64,
    pub root: String,
    pub apparent_size: bool,
    pub count_hard_links: bool,
    pub cross_filesystems: bool,
    pub ignore_dirs: Vec<String>,
}

#[derive(Debug)]
pub struct SnapshotList {
    pub database: DatabaseSummary,
    pub snapshots: Vec<SnapshotSummary>,
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum ExploreSort {
    Size,
    Modified,
    Name,
}

#[derive(Debug, Clone, Copy, clap::ValueEnum, PartialEq, Eq)]
pub enum ExploreKind {
    All,
    Directory,
    File,
    Symlink,
    Other,
}

#[derive(Debug)]
pub struct ExploreOptions<'a> {
    pub path: &'a str,
    pub snapshot_id: Option<i64>,
    pub min_size: u128,
    pub kind: ExploreKind,
    pub sort: ExploreSort,
    pub reverse: bool,
    pub limit: usize,
}

#[derive(Debug)]
pub struct ExploreResult {
    pub database: DatabaseSummary,
    pub snapshot: SnapshotSummary,
    pub target: SnapshotEntry,
    pub matched_entries: usize,
    pub returned_entries: usize,
    pub entries: Vec<SnapshotEntry>,
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum DiffSort {
    Change,
    Before,
    After,
    Name,
}

#[derive(Debug)]
pub struct DiffOptions<'a> {
    pub path: &'a str,
    pub from_snapshot_id: Option<i64>,
    pub to_snapshot_id: Option<i64>,
    pub min_change: u128,
    pub kind: ExploreKind,
    pub sort: DiffSort,
    pub reverse: bool,
    pub limit: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffChange {
    Added,
    Removed,
    Modified,
    Unchanged,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffEntry {
    pub path: String,
    pub change: DiffChange,
    pub kind_before: Option<EntryKind>,
    pub kind_after: Option<EntryKind>,
    pub size_before_bytes: Option<u64>,
    pub size_after_bytes: Option<u64>,
    pub size_delta_bytes: i64,
    pub own_size_before_bytes: Option<u64>,
    pub own_size_after_bytes: Option<u64>,
    pub own_size_delta_bytes: i64,
    pub modified_before_unix_seconds: Option<i64>,
    pub modified_after_unix_seconds: Option<i64>,
    pub entry_count_before: Option<u64>,
    pub entry_count_after: Option<u64>,
    pub metadata_error_before: Option<bool>,
    pub metadata_error_after: Option<bool>,
}

#[derive(Debug)]
pub struct DiffResult {
    pub database: DatabaseSummary,
    pub from_snapshot: SnapshotSummary,
    pub to_snapshot: SnapshotSummary,
    pub target: DiffEntry,
    pub matched_entries: usize,
    pub returned_entries: usize,
    pub entries: Vec<DiffEntry>,
}

pub fn create(
    root: &Path,
    output: &Path,
    force: bool,
    walk_options: &WalkOptions,
) -> Result<(SnapshotCreated, WalkResult)> {
    capture::create(root, output, force, walk_options)
}

pub fn list(path: &Path) -> Result<SnapshotList> {
    query::list(path)
}

pub fn explore(path: &Path, options: ExploreOptions<'_>) -> Result<ExploreResult> {
    query::explore(path, options)
}

pub fn diff(path: &Path, options: DiffOptions<'_>) -> Result<DiffResult> {
    query::diff(path, options)
}

pub use render::{write_created, write_diff, write_explore, write_list};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TraversalSorting;
    use std::{
        collections::BTreeSet,
        fs,
        path::{Path, PathBuf},
        sync::atomic::{AtomicU64, Ordering},
    };

    static TEST_DIRECTORY_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            let counter = TEST_DIRECTORY_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "dua-snapshot-test-{}-{counter}",
                std::process::id()
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn walk_options() -> WalkOptions {
        WalkOptions {
            threads: 1,
            count_hard_links: false,
            apparent_size: true,
            sorting: TraversalSorting::AlphabeticalByFileName,
            cross_filesystems: true,
            ignore_dirs: BTreeSet::new(),
        }
    }

    #[test]
    fn captures_history_and_queries_snapshots_and_differences() {
        let temporary = TestDirectory::new();
        let root = temporary.path().join("root");
        let cache = root.join("cache");
        fs::create_dir_all(&cache).unwrap();
        fs::write(cache.join("data"), vec![0; 10]).unwrap();
        fs::write(root.join("obsolete"), vec![0; 3]).unwrap();
        let database = temporary.path().join("history.dua");

        let (first, first_result) = create(&root, &database, false, &walk_options()).unwrap();
        assert_eq!(first.snapshot_id, 1);
        assert_eq!(first_result.num_errors, 0);

        fs::write(cache.join("data"), vec![0; 25]).unwrap();
        fs::write(root.join("added"), vec![0; 5]).unwrap();
        fs::create_dir_all(root.join("new/deep")).unwrap();
        fs::write(root.join("new/deep/item"), vec![0; 7]).unwrap();
        fs::remove_file(root.join("obsolete")).unwrap();
        let (second, second_result) = create(&root, &database, false, &walk_options()).unwrap();
        assert_eq!(second.snapshot_id, 2);
        assert_eq!(second_result.num_errors, 0);

        let history = list(&database).unwrap();
        assert_eq!(
            history
                .snapshots
                .iter()
                .map(|snapshot| snapshot.id)
                .collect::<Vec<_>>(),
            vec![2, 1]
        );

        let first_cache = explore(
            &database,
            ExploreOptions {
                path: "cache",
                snapshot_id: Some(1),
                min_size: 0,
                kind: ExploreKind::All,
                sort: ExploreSort::Size,
                reverse: false,
                limit: 50,
            },
        )
        .unwrap();
        assert_eq!(first_cache.snapshot.id, 1);
        assert_eq!(first_cache.entries[0].path, "cache/data");
        assert_eq!(first_cache.entries[0].size_bytes, 10);

        let latest_files = explore(
            &database,
            ExploreOptions {
                path: ".",
                snapshot_id: None,
                min_size: 4,
                kind: ExploreKind::File,
                sort: ExploreSort::Size,
                reverse: false,
                limit: 1,
            },
        )
        .unwrap();
        assert_eq!(latest_files.snapshot.id, 2);
        assert_eq!(latest_files.matched_entries, 1);
        assert_eq!(latest_files.entries[0].path, "added");

        let direct_difference = diff(
            &database,
            DiffOptions {
                path: ".",
                from_snapshot_id: Some(1),
                to_snapshot_id: Some(2),
                min_change: 1,
                kind: ExploreKind::All,
                sort: DiffSort::Change,
                reverse: false,
                limit: 50,
            },
        )
        .unwrap();
        assert!(direct_difference
            .entries
            .iter()
            .any(|entry| entry.path == "cache"));
        assert!(direct_difference
            .entries
            .iter()
            .all(|entry| entry.path != "cache/data"));

        let difference = diff(
            &database,
            DiffOptions {
                path: ".",
                from_snapshot_id: None,
                to_snapshot_id: None,
                min_change: 1,
                kind: ExploreKind::All,
                sort: DiffSort::Change,
                reverse: false,
                limit: 0,
            },
        )
        .unwrap();
        assert_eq!(difference.from_snapshot.id, 1);
        assert_eq!(difference.to_snapshot.id, 2);
        assert!(difference.entries.iter().any(|entry| {
            entry.path == "added"
                && entry.change == DiffChange::Added
                && entry.size_delta_bytes == 5
        }));
        assert!(difference.entries.iter().any(|entry| {
            entry.path == "obsolete"
                && entry.change == DiffChange::Removed
                && entry.size_delta_bytes == -3
        }));
        let cache_difference = diff(
            &database,
            DiffOptions {
                path: "cache",
                from_snapshot_id: Some(1),
                to_snapshot_id: Some(2),
                min_change: 1,
                kind: ExploreKind::All,
                sort: DiffSort::Change,
                reverse: false,
                limit: 50,
            },
        )
        .unwrap();
        assert!(cache_difference.entries.iter().any(|entry| {
            entry.path == "cache/data"
                && entry.change == DiffChange::Modified
                && entry.size_delta_bytes == 15
        }));

        let new_difference = diff(
            &database,
            DiffOptions {
                path: "new/deep",
                from_snapshot_id: Some(1),
                to_snapshot_id: Some(2),
                min_change: 1,
                kind: ExploreKind::All,
                sort: DiffSort::Change,
                reverse: false,
                limit: 50,
            },
        )
        .unwrap();
        assert!(new_difference.entries.iter().any(|entry| {
            entry.path == "new/deep/item"
                && entry.change == DiffChange::Added
                && entry.size_delta_bytes == 7
        }));
    }

    #[test]
    fn stores_paths_as_parent_and_name_components() {
        let temporary = TestDirectory::new();
        let root = temporary.path().join("root");
        fs::create_dir_all(root.join("nested")).unwrap();
        fs::write(root.join("nested/data"), vec![0; 10]).unwrap();
        let database = temporary.path().join("history.dua");
        create(&root, &database, false, &walk_options()).unwrap();

        let connection = database::open_readonly(&database).unwrap();
        let columns = connection
            .prepare("SELECT name FROM pragma_table_info('paths') ORDER BY cid")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(columns, ["id", "parent_id", "name"]);

        let indexes = connection
            .prepare("SELECT name FROM sqlite_schema WHERE type = 'index' ORDER BY name")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(indexes.iter().any(|name| name == "paths_parent_name"));
        assert!(!indexes.iter().any(|name| name == "entries_path_snapshot"));
        assert!(!indexes.iter().any(|name| name == "entries_snapshot_size"));
        assert!(!indexes
            .iter()
            .any(|name| name == "entries_snapshot_modified"));
    }

    #[test]
    fn rejects_mismatched_scan_settings_and_non_snapshot_files() {
        let temporary = TestDirectory::new();
        let root = temporary.path().join("root");
        fs::create_dir(&root).unwrap();
        let database = temporary.path().join("history.dua");
        create(&root, &database, false, &walk_options()).unwrap();

        let mut changed_options = walk_options();
        changed_options.apparent_size = false;
        assert!(create(&root, &database, false, &changed_options).is_err());

        let text_file = temporary.path().join("old.json");
        fs::write(&text_file, b"{\"schema_version\":1}").unwrap();
        assert!(list(&text_file).is_err());

        let old_database = temporary.path().join("old.dua");
        let connection = rusqlite::Connection::open(&old_database).unwrap();
        connection
            .execute_batch("PRAGMA application_id = 1146437937; PRAGMA user_version = 1;")
            .unwrap();
        drop(connection);
        assert!(list(&old_database)
            .unwrap_err()
            .to_string()
            .contains("Unsupported snapshot schema version 1"));
    }

    #[test]
    fn force_replaces_snapshot_history() {
        let temporary = TestDirectory::new();
        let root = temporary.path().join("root");
        fs::create_dir(&root).unwrap();
        let database = temporary.path().join("history.dua");
        create(&root, &database, false, &walk_options()).unwrap();
        create(&root, &database, false, &walk_options()).unwrap();

        let (replacement, _) = create(&root, &database, true, &walk_options()).unwrap();
        assert_eq!(replacement.snapshot_id, 1);
        assert_eq!(list(&database).unwrap().snapshots.len(), 1);
    }

    #[test]
    fn excludes_a_snapshot_database_stored_inside_the_captured_root() {
        let temporary = TestDirectory::new();
        let root = temporary.path().join("root");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("data"), vec![0; 10]).unwrap();
        let database = root.join("history.dua");
        create(&root, &database, false, &walk_options()).unwrap();
        create(&root, &database, false, &walk_options()).unwrap();

        for snapshot_id in [1, 2] {
            let result = explore(
                &database,
                ExploreOptions {
                    path: ".",
                    snapshot_id: Some(snapshot_id),
                    min_size: 0,
                    kind: ExploreKind::All,
                    sort: ExploreSort::Name,
                    reverse: false,
                    limit: 0,
                },
            )
            .unwrap();
            assert!(result
                .entries
                .iter()
                .all(|entry| !entry.path.starts_with("history.dua")));
        }
    }
}
