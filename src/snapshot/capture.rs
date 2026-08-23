use super::{
    database::{self, DatabaseConfig},
    EntryKind, SnapshotCreated,
};
use crate::{crossdev, traverse::size_on_disk, InodeFilter, WalkOptions, WalkResult};
use anyhow::{bail, Context, Result};
use rusqlite::{Connection, Transaction};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

static TEMPORARY_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

struct DirectoryFrame {
    depth: usize,
    path_id: i64,
    size_bytes: i64,
    entry_count: i64,
}

struct CapturedSnapshot {
    id: i64,
    created_unix_seconds: i64,
    entry_count: i64,
    total_size_bytes: i64,
    io_errors: i64,
}

type WalkEntry = jwalk::DirEntry<((), Option<Result<fs::Metadata, jwalk::Error>>)>;

pub fn create(
    root: &Path,
    output: &Path,
    force: bool,
    walk_options: &WalkOptions,
) -> Result<(SnapshotCreated, WalkResult)> {
    if output == Path::new("-") {
        bail!("SQLite snapshots require a file path; '-' is not supported");
    }
    let root = gix_path::realpath(root)
        .with_context(|| format!("Could not resolve snapshot root '{}':", root.display()))?;
    if !root.is_dir() {
        bail!("Snapshot root must be a directory: '{}'", root.display());
    }
    let config = DatabaseConfig::from_walk_options(&root, walk_options);
    let output_path = absolute_output_path(output)?;

    let captured = if output.exists() && !force {
        let mut connection = database::open_writable(output)?;
        validate_config(&connection, &config)?;
        capture(
            &mut connection,
            &root,
            walk_options,
            &sqlite_files(&output_path),
        )?
    } else {
        create_replacement_database(output, &output_path, force, &config, &root, walk_options)?
    };

    let io_errors = u64::try_from(captured.io_errors)?;
    Ok((
        SnapshotCreated {
            database: output.to_string_lossy().into_owned(),
            root: config.root,
            snapshot_id: captured.id,
            created_unix_seconds: captured.created_unix_seconds,
            entries: u64::try_from(captured.entry_count)?,
            size_bytes: u64::try_from(captured.total_size_bytes)?,
            io_errors,
        },
        WalkResult {
            num_errors: io_errors,
        },
    ))
}

fn create_replacement_database(
    output: &Path,
    output_path: &Path,
    force: bool,
    config: &DatabaseConfig,
    root: &Path,
    walk_options: &WalkOptions,
) -> Result<CapturedSnapshot> {
    if output.exists() && !force {
        bail!("Snapshot database '{}' already exists", output.display());
    }
    let temporary = TemporaryDatabase::new(output)?;
    let captured = {
        let mut connection = database::open_new(temporary.path())?;
        database::initialize(&mut connection, config)?;
        let mut excluded_files = sqlite_files(output_path);
        excluded_files.extend(sqlite_files(temporary.path()));
        capture(&mut connection, root, walk_options, &excluded_files)?
    };
    temporary.persist(output, force)?;
    Ok(captured)
}

fn capture(
    connection: &mut Connection,
    root: &Path,
    walk_options: &WalkOptions,
    excluded_files: &[PathBuf],
) -> Result<CapturedSnapshot> {
    let device_id = crossdev::init(root)
        .with_context(|| format!("Could not inspect snapshot root '{}':", root.display()))?;
    let created_unix_seconds = system_time_seconds(SystemTime::now()).unwrap_or(0);
    let transaction = connection.transaction()?;
    transaction.execute(
        "INSERT INTO snapshots (
            created_unix_seconds, entry_count, total_size_bytes, io_errors
        ) VALUES (?1, 0, 0, 0)",
        [created_unix_seconds],
    )?;
    let snapshot_id = transaction.last_insert_rowid();

    let (entry_count, total_size_bytes, io_errors) = scan_into_database(
        &transaction,
        snapshot_id,
        root,
        walk_options,
        device_id,
        excluded_files,
    )?;
    transaction.execute(
        "UPDATE snapshots
         SET entry_count = ?1, total_size_bytes = ?2, io_errors = ?3
         WHERE id = ?4",
        (entry_count, total_size_bytes, io_errors, snapshot_id),
    )?;
    transaction.commit()?;

    Ok(CapturedSnapshot {
        id: snapshot_id,
        created_unix_seconds,
        entry_count,
        total_size_bytes,
        io_errors,
    })
}

fn scan_into_database(
    transaction: &Transaction<'_>,
    snapshot_id: i64,
    root: &Path,
    walk_options: &WalkOptions,
    device_id: u64,
    excluded_files: &[PathBuf],
) -> Result<(i64, i64, i64)> {
    let mut insert_path = transaction.prepare(
        "INSERT INTO paths (parent_id, name)
         VALUES (?1, ?2)
         ON CONFLICT(parent_id, name) DO NOTHING",
    )?;
    let mut select_path =
        transaction.prepare("SELECT id FROM paths WHERE parent_id = ?1 AND name = ?2")?;
    let mut insert_entry = transaction.prepare(
        "INSERT INTO entries (
            snapshot_id, path_id, kind, size_bytes, own_size_bytes,
            modified_unix_seconds, entry_count, metadata_error
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7)",
    )?;
    let mut finalize_directory = transaction.prepare(
        "UPDATE entries SET size_bytes = ?1, entry_count = ?2
         WHERE snapshot_id = ?3 AND path_id = ?4",
    )?;

    let mut directories = Vec::new();
    let mut inodes = InodeFilter::default();
    let mut io_errors = 0i64;
    let mut entries_seen = 0i64;
    let mut root_total = None;

    for entry in walk_options.iter_from_path(root, device_id, false) {
        let mut entry = match entry {
            Ok(entry) => entry,
            Err(_) => {
                io_errors = io_errors
                    .checked_add(1)
                    .context("IO error count overflow")?;
                continue;
            }
        };
        let entry_path = entry.path();
        if excluded_files
            .iter()
            .any(|path| entry_path.as_path() == path.as_path())
        {
            continue;
        }
        finalize_to_depth(
            &mut directories,
            entry.depth,
            snapshot_id,
            &mut finalize_directory,
            &mut root_total,
        )?;

        let parent_id = directories.last().map(|directory| directory.path_id);
        if entry.depth != 0 && parent_id.is_none() {
            bail!("Traversal produced an entry without a parent directory");
        }
        let kind = entry_kind(&entry);
        let (own_size_bytes, modified_unix_seconds, metadata_error) = entry_metadata(
            &mut entry,
            walk_options,
            device_id,
            &mut inodes,
            &mut io_errors,
        )?;

        let path_id = if entry.depth == 0 {
            database::ROOT_PATH_ID
        } else {
            let parent_id = parent_id.context("Traversal produced an entry without a parent")?;
            let name = entry.file_name.to_string_lossy();
            let inserted = insert_path.execute((parent_id, &name))?;
            if inserted == 1 {
                transaction.last_insert_rowid()
            } else {
                select_path.query_row((parent_id, &name), |row| row.get(0))?
            }
        };
        insert_entry.execute((
            snapshot_id,
            path_id,
            kind.database_value(),
            own_size_bytes,
            own_size_bytes,
            modified_unix_seconds,
            metadata_error,
        ))?;
        entries_seen = entries_seen
            .checked_add(1)
            .context("Entry count exceeds SQLite limits")?;

        if kind == EntryKind::Directory {
            directories.push(DirectoryFrame {
                depth: entry.depth,
                path_id,
                size_bytes: own_size_bytes,
                entry_count: 1,
            });
        } else if let Some(parent) = directories.last_mut() {
            add_to_directory(parent, own_size_bytes, 1)?;
        }
    }

    finalize_to_depth(
        &mut directories,
        0,
        snapshot_id,
        &mut finalize_directory,
        &mut root_total,
    )?;
    while let Some(directory) = directories.pop() {
        finalize_frame(
            directory,
            &mut directories,
            snapshot_id,
            &mut finalize_directory,
            &mut root_total,
        )?;
    }

    let total_size = root_total.context("Traversal did not produce a root directory")?;
    Ok((entries_seen, total_size, io_errors))
}

fn finalize_to_depth(
    directories: &mut Vec<DirectoryFrame>,
    depth: usize,
    snapshot_id: i64,
    statement: &mut rusqlite::Statement<'_>,
    root_total: &mut Option<i64>,
) -> Result<()> {
    while directories
        .last()
        .is_some_and(|directory| directory.depth >= depth)
    {
        let directory = directories
            .pop()
            .expect("a directory was present immediately before popping it");
        finalize_frame(directory, directories, snapshot_id, statement, root_total)?;
    }
    Ok(())
}

fn finalize_frame(
    directory: DirectoryFrame,
    parents: &mut [DirectoryFrame],
    snapshot_id: i64,
    statement: &mut rusqlite::Statement<'_>,
    root_total: &mut Option<i64>,
) -> Result<()> {
    statement.execute((
        directory.size_bytes,
        directory.entry_count,
        snapshot_id,
        directory.path_id,
    ))?;
    if let Some(parent) = parents.last_mut() {
        add_to_directory(parent, directory.size_bytes, directory.entry_count)?;
    } else {
        *root_total = Some(directory.size_bytes);
    }
    Ok(())
}

fn add_to_directory(directory: &mut DirectoryFrame, size: i64, count: i64) -> Result<()> {
    directory.size_bytes = directory
        .size_bytes
        .checked_add(size)
        .context("Directory size exceeds SQLite limits")?;
    directory.entry_count = directory
        .entry_count
        .checked_add(count)
        .context("Directory entry count exceeds SQLite limits")?;
    Ok(())
}

fn entry_metadata(
    entry: &mut WalkEntry,
    walk_options: &WalkOptions,
    device_id: u64,
    inodes: &mut InodeFilter,
    io_errors: &mut i64,
) -> Result<(i64, Option<i64>, bool)> {
    let mut metadata_error = false;
    let metadata = match entry.client_state.take() {
        Some(Ok(metadata)) => Some(metadata),
        Some(Err(_)) => {
            increment_io_errors(io_errors)?;
            metadata_error = true;
            None
        }
        None => match fs::symlink_metadata(entry.path()) {
            Ok(metadata) => Some(metadata),
            Err(_) => {
                increment_io_errors(io_errors)?;
                metadata_error = true;
                None
            }
        },
    };
    let Some(metadata) = metadata else {
        return Ok((0, None, metadata_error));
    };

    let own_size = if (walk_options.count_hard_links || inodes.add(&metadata))
        && (walk_options.cross_filesystems || crossdev::is_same_device(device_id, &metadata))
    {
        if walk_options.apparent_size {
            metadata.len()
        } else {
            match size_on_disk(&entry.parent_path, Path::new(&entry.file_name), &metadata) {
                Ok(size) => size,
                Err(_) => {
                    increment_io_errors(io_errors)?;
                    metadata_error = true;
                    0
                }
            }
        }
    } else {
        0
    };
    let own_size = i64::try_from(own_size).context("Entry size exceeds SQLite limits")?;
    let modified_unix_seconds = match metadata.modified() {
        Ok(modified) => system_time_seconds(modified),
        Err(_) => {
            increment_io_errors(io_errors)?;
            metadata_error = true;
            None
        }
    };
    Ok((own_size, modified_unix_seconds, metadata_error))
}

fn increment_io_errors(io_errors: &mut i64) -> Result<()> {
    *io_errors = io_errors
        .checked_add(1)
        .context("IO error count overflow")?;
    Ok(())
}

fn entry_kind(
    entry: &jwalk::DirEntry<((), Option<Result<fs::Metadata, jwalk::Error>>)>,
) -> EntryKind {
    if entry.file_type.is_dir() {
        EntryKind::Directory
    } else if entry.file_type.is_file() {
        EntryKind::File
    } else if entry.file_type.is_symlink() {
        EntryKind::Symlink
    } else {
        EntryKind::Other
    }
}

fn system_time_seconds(time: SystemTime) -> Option<i64> {
    match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => i64::try_from(duration.as_secs()).ok(),
        Err(error) => i64::try_from(error.duration().as_secs())
            .ok()
            .and_then(|seconds| seconds.checked_neg()),
    }
}

fn validate_config(connection: &Connection, expected: &DatabaseConfig) -> Result<()> {
    let actual = database::load_config(connection)?;
    if actual != *expected {
        bail!(
            "Snapshot root or scan settings differ from this database; use a new output path or --force"
        );
    }
    Ok(())
}

fn absolute_output_path(output: &Path) -> Result<PathBuf> {
    let parent = output.parent().unwrap_or_else(|| Path::new("."));
    let parent = gix_path::realpath(parent).with_context(|| {
        format!(
            "Could not resolve snapshot database directory '{}':",
            parent.display()
        )
    })?;
    let file_name = output
        .file_name()
        .context("Snapshot database output must have a file name")?;
    Ok(parent.join(file_name))
}

fn sqlite_files(database: &Path) -> Vec<PathBuf> {
    ["", "-journal", "-wal", "-shm"]
        .into_iter()
        .map(|suffix| {
            let mut path = database.as_os_str().to_os_string();
            path.push(suffix);
            PathBuf::from(path)
        })
        .collect()
}

struct TemporaryDatabase {
    path: PathBuf,
    persisted: bool,
}

impl TemporaryDatabase {
    fn new(output: &Path) -> Result<Self> {
        let parent = output.parent().unwrap_or_else(|| Path::new("."));
        let parent = gix_path::realpath(parent).with_context(|| {
            format!(
                "Could not resolve snapshot database directory '{}':",
                parent.display()
            )
        })?;
        let file_name = output
            .file_name()
            .context("Snapshot database output must have a file name")?
            .to_string_lossy();
        for _ in 0..100 {
            let counter = TEMPORARY_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
            let candidate =
                parent.join(format!(".{file_name}.tmp-{}-{counter}", std::process::id()));
            if !candidate.exists() {
                return Ok(Self {
                    path: candidate,
                    persisted: false,
                });
            }
        }
        bail!("Could not allocate a temporary snapshot database path")
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn persist(mut self, output: &Path, force: bool) -> Result<()> {
        if output.exists() && !force {
            bail!("Snapshot database '{}' already exists", output.display());
        }
        match fs::rename(&self.path, output) {
            Ok(()) => {}
            Err(_error) if force && output.exists() => {
                fs::remove_file(output).with_context(|| {
                    format!(
                        "Could not replace snapshot database '{}':",
                        output.display()
                    )
                })?;
                fs::rename(&self.path, output).with_context(|| {
                    format!(
                        "Could not install snapshot database '{}':",
                        output.display()
                    )
                })?;
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "Could not install snapshot database '{}':",
                        output.display()
                    )
                })
            }
        }
        self.persisted = true;
        Ok(())
    }
}

impl Drop for TemporaryDatabase {
    fn drop(&mut self) {
        if !self.persisted {
            let _ = fs::remove_file(&self.path);
        }
    }
}
