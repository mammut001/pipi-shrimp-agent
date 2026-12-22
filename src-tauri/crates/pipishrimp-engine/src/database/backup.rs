use super::schema::{checkpoint_database, current_schema_version, refuse_newer_schema};
use super::{
    get_data_directory, get_db, get_db_path, init_database, path_with_suffix, storage_error,
};
use rusqlite::{Connection, Result as SqliteResult};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DbBackupEntry {
    pub name: String,
    pub path: String,
    pub created_at: i64,
    pub schema_version: i64,
    pub size_bytes: u64,
}

const MAX_DATABASE_BACKUPS: usize = 10;

pub fn get_backup_directory() -> SqliteResult<PathBuf> {
    let backup_dir = get_data_directory().join("backups");
    fs::create_dir_all(&backup_dir)
        .map_err(|e| storage_error(format!("Failed to create backup directory: {}", e)))?;
    Ok(backup_dir)
}

fn parse_backup_schema_version(file_name: &str) -> Option<i64> {
    file_name
        .strip_prefix("db-")?
        .strip_suffix(".sqlite")?
        .rsplit_once("-v")?
        .1
        .parse::<i64>()
        .ok()
}

pub fn list_database_backups() -> SqliteResult<Vec<DbBackupEntry>> {
    let backup_dir = get_backup_directory()?;
    let mut backups = Vec::new();

    for entry in fs::read_dir(&backup_dir)
        .map_err(|e| storage_error(format!("Failed to read backup directory: {}", e)))?
    {
        let entry =
            entry.map_err(|e| storage_error(format!("Failed to read backup entry: {}", e)))?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }

        let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !file_name.starts_with("db-") || !file_name.ends_with(".sqlite") {
            continue;
        }

        let metadata = entry
            .metadata()
            .map_err(|e| storage_error(format!("Failed to read backup metadata: {}", e)))?;
        let created_at = metadata
            .modified()
            .ok()
            .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| duration.as_secs() as i64)
            .unwrap_or(0);

        backups.push(DbBackupEntry {
            name: file_name.to_string(),
            path: path.display().to_string(),
            created_at,
            schema_version: parse_backup_schema_version(file_name).unwrap_or(0),
            size_bytes: metadata.len(),
        });
    }

    backups.sort_by(|left, right| right.name.cmp(&left.name));
    Ok(backups)
}

pub(super) fn rotate_backups(backup_dir: &Path, keep: usize) -> SqliteResult<()> {
    let mut backups = list_database_backups()?;
    backups.sort_by(|left, right| right.name.cmp(&left.name));

    for backup in backups.into_iter().skip(keep) {
        let backup_path = backup_dir.join(&backup.name);
        if backup_path.exists() {
            fs::remove_file(&backup_path).map_err(|e| {
                storage_error(format!(
                    "Failed to remove old backup {}: {}",
                    backup_path.display(),
                    e
                ))
            })?;
        }
    }

    Ok(())
}

/// Reserve a backup file name that no other process (or earlier call in the
/// same second) uses: the name carries milliseconds and a taken name moves
/// to the next millisecond, so names stay unique and sort by time.
fn reserve_backup_path(backup_dir: &Path, schema_version: i64) -> SqliteResult<PathBuf> {
    let now = chrono::Local::now();
    for n in 0..10_000 {
        let at = now + chrono::Duration::milliseconds(n);
        let name = format!(
            "db-{}-v{}.sqlite",
            at.format("%Y%m%d-%H%M%S%3f"),
            schema_version
        );
        let path = backup_dir.join(name);
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(_) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(storage_error(format!(
                    "Failed to create database backup at {}: {}",
                    path.display(),
                    e
                )))
            }
        }
    }
    Err(storage_error("Failed to find a free database backup name"))
}

/// `busy == 0` means every committed frame is in the main database file.
fn wal_checkpoint_finished(conn: &Connection) -> SqliteResult<bool> {
    // `execute` / `execute_batch` drop the result row. A blocked checkpoint
    // still returns SQLITE_OK with busy=1, so the flag has to be read.
    let busy: i64 = conn.query_row("PRAGMA wal_checkpoint(FULL)", [], |row| row.get(0))?;
    Ok(busy == 0)
}

/// Retry a blocked checkpoint a few times. A copy taken while it is still
/// busy omits commits that exist only in the WAL.
fn checkpoint_finished_for_copy(conn: &Connection) -> SqliteResult<bool> {
    const ATTEMPTS: u32 = 5;
    // Readers make FULL return busy=1. Keep each attempt short so a long
    // busy_timeout on this connection cannot stall the export.
    struct RestoreTimeout<'a>(&'a Connection);
    impl Drop for RestoreTimeout<'_> {
        fn drop(&mut self) {
            let _ = self.0.busy_timeout(std::time::Duration::from_secs(15));
        }
    }
    let _restore = RestoreTimeout(conn);
    conn.busy_timeout(std::time::Duration::from_millis(50))?;

    for attempt in 0..ATTEMPTS {
        if wal_checkpoint_finished(conn)? {
            return Ok(true);
        }
        if attempt + 1 < ATTEMPTS {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
    Ok(false)
}

/// `VACUUM INTO` writes a consistent snapshot that includes committed data
/// still sitting in the `-wal` file, even while other connections are open.
fn vacuum_into(db_path: &Path, backup_path: &Path) -> SqliteResult<()> {
    let conn = Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(std::time::Duration::from_secs(15))?;
    conn.execute("VACUUM INTO ?1", [backup_path.to_string_lossy().as_ref()])?;
    Ok(())
}

pub fn backup_before_migration(db_path: &Path, schema_version: i64) -> SqliteResult<PathBuf> {
    let backup_dir = get_backup_directory()?;
    let backup_path = reserve_backup_path(&backup_dir, schema_version)?;

    // Not a readable SQLite database (or a snapshot is impossible): fall back
    // to checkpointing the WAL into data.db and copying the file.
    let result = vacuum_into(db_path, &backup_path).or_else(|_| {
        if let Ok(conn) = Connection::open(db_path) {
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        }
        fs::copy(db_path, &backup_path).map(|_| ()).map_err(|e| {
            storage_error(format!(
                "Failed to create database backup at {}: {}",
                backup_path.display(),
                e
            ))
        })
    });
    if let Err(e) = result {
        let _ = fs::remove_file(&backup_path);
        return Err(e);
    }

    rotate_backups(&backup_dir, MAX_DATABASE_BACKUPS)?;
    Ok(backup_path)
}

pub(super) fn validate_backup_path(backup_path: &Path) -> SqliteResult<PathBuf> {
    let canonical_backup_path = backup_path.canonicalize().map_err(|e| {
        storage_error(format!(
            "Failed to access backup {}: {}",
            backup_path.display(),
            e
        ))
    })?;
    let backup_dir = get_backup_directory()?
        .canonicalize()
        .map_err(|e| storage_error(format!("Failed to access backup directory: {}", e)))?;

    // AUDIT-FIX [R2-06] — Use `is_within_dir` so a sibling like
    // `{backup_dir}-evil/...` cannot pass a naive prefix / starts_with check.
    if !crate::path_security::is_within_dir(&canonical_backup_path, &backup_dir) {
        return Err(storage_error(format!(
            "Backup path {} is outside the managed backup directory",
            backup_path.display()
        )));
    }

    Ok(canonical_backup_path)
}

fn copy_database_file(source_path: &Path, destination_path: &Path) -> SqliteResult<PathBuf> {
    if let Some(parent) = destination_path.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            storage_error(format!(
                "Failed to prepare export directory {}: {}",
                parent.display(),
                e
            ))
        })?;
    }

    fs::copy(source_path, destination_path).map_err(|e| {
        storage_error(format!(
            "Failed to copy database from {} to {}: {}",
            source_path.display(),
            destination_path.display(),
            e
        ))
    })?;

    Ok(destination_path.to_path_buf())
}

/// Snapshot via `VACUUM INTO` when a checkpoint cannot fold the WAL.
/// rusqlite is built without the `backup` feature, so the online backup API
/// is not linked; `VACUUM INTO` is the same snapshot and is in the bundled
/// SQLite.
fn vacuum_snapshot(db_path: &Path, destination_path: &Path) -> SqliteResult<PathBuf> {
    if let Some(parent) = destination_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| {
                storage_error(format!(
                    "Failed to prepare export directory {}: {}",
                    parent.display(),
                    e
                ))
            })?;
        }
    }
    let partial = path_with_suffix(destination_path, ".partial");
    let _ = fs::remove_file(&partial);
    if let Err(e) = vacuum_into(db_path, &partial) {
        let _ = fs::remove_file(&partial);
        return Err(e);
    }
    if destination_path.exists() {
        if let Err(e) = fs::remove_file(destination_path) {
            let _ = fs::remove_file(&partial);
            return Err(storage_error(format!(
                "Failed to replace export {}: {}",
                destination_path.display(),
                e
            )));
        }
    }
    fs::rename(&partial, destination_path).map_err(|e| {
        storage_error(format!(
            "Failed to finish export at {}: {}",
            destination_path.display(),
            e
        ))
    })?;
    Ok(destination_path.to_path_buf())
}

pub fn export_database_backup_file(
    destination_path: &Path,
    backup_source_path: Option<&Path>,
) -> SqliteResult<PathBuf> {
    if let Some(backup_source_path) = backup_source_path {
        let source_path = validate_backup_path(backup_source_path)?;
        return copy_database_file(&source_path, destination_path);
    }

    let db_path = get_db_path();
    let guard = get_db()?;
    if let Some(conn) = guard.as_ref() {
        if !checkpoint_finished_for_copy(conn)? {
            // A busy checkpoint leaves the newest commits in the WAL. Copying
            // the main file would drop them.
            return vacuum_snapshot(&db_path, destination_path);
        }
    }
    copy_database_file(&db_path, destination_path)
}

pub fn restore_database_from_backup(backup_path: &Path) -> SqliteResult<()> {
    let validated_backup_path = validate_backup_path(backup_path)?;
    // Refuse a backup from a newer build before the live files are touched.
    refuse_newer_schema(&Connection::open_with_flags(
        &validated_backup_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?)?;
    let db_path = get_db_path();
    let wal_path = path_with_suffix(&db_path, "-wal");
    let shm_path = path_with_suffix(&db_path, "-shm");

    // Copy the backup next to the live database first. The safety backup taken below rotates old
    // backups away, and may remove the very file being restored (the oldest of the kept ones);
    // by then the live database would already be gone. Nothing is touched if this copy fails.
    struct Staged(Option<PathBuf>);
    impl Drop for Staged {
        fn drop(&mut self) {
            if let Some(p) = self.0.take() {
                let _ = fs::remove_file(p);
            }
        }
    }
    let staged_path = path_with_suffix(&db_path, ".restore-tmp");
    copy_database_file(&validated_backup_path, &staged_path)?;
    let mut staged = Staged(Some(staged_path.clone()));

    let existing_schema_version = {
        let guard = get_db()?;
        if let Some(conn) = guard.as_ref() {
            checkpoint_database(conn)?;
            current_schema_version(conn)
        } else if db_path.exists() {
            Connection::open(&db_path)
                .map(|conn| current_schema_version(&conn))
                .unwrap_or(0)
        } else {
            0
        }
    };

    if db_path.exists()
        && fs::metadata(&db_path)
            .map(|metadata| metadata.len())
            .unwrap_or(0)
            > 0
    {
        backup_before_migration(&db_path, existing_schema_version)?;
    }

    {
        let mut guard = get_db()?;
        *guard = None;
    }

    if wal_path.exists() {
        fs::remove_file(&wal_path).map_err(|e| {
            storage_error(format!(
                "Failed to remove WAL file {}: {}",
                wal_path.display(),
                e
            ))
        })?;
    }
    if shm_path.exists() {
        fs::remove_file(&shm_path).map_err(|e| {
            storage_error(format!(
                "Failed to remove SHM file {}: {}",
                shm_path.display(),
                e
            ))
        })?;
    }
    if db_path.exists() {
        fs::remove_file(&db_path).map_err(|e| {
            storage_error(format!(
                "Failed to replace database {}: {}",
                db_path.display(),
                e
            ))
        })?;
    }

    fs::rename(&staged_path, &db_path).map_err(|e| {
        storage_error(format!(
            "Failed to put the restored database in place at {}: {}",
            db_path.display(),
            e
        ))
    })?;
    staged.0 = None;
    init_database()
}
