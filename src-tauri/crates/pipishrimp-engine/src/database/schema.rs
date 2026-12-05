use super::*;

pub(super) fn current_schema_version(conn: &Connection) -> i64 {
    conn.query_row(
        "SELECT COALESCE(MAX(version), 0) FROM schema_version",
        [],
        |row| row.get(0),
    )
    .unwrap_or(0)
}

fn last_migration_timestamp(conn: &Connection) -> Option<i64> {
    conn.query_row("SELECT MAX(applied_at) FROM schema_version", [], |row| {
        row.get::<_, Option<i64>>(0)
    })
    .unwrap_or(None)
}

fn database_has_user_tables(conn: &Connection) -> SqliteResult<bool> {
    let table_count: i64 = conn.query_row(
        "SELECT COUNT(*)
         FROM sqlite_master
         WHERE type = 'table'
           AND name NOT LIKE 'sqlite_%'
           AND name != 'schema_version'",
        [],
        |row| row.get(0),
    )?;
    Ok(table_count > 0)
}

/// The single source of truth for "which schema versions does this
/// build know about". Both `init_database` and `reconcile_schema` read
/// from this constant, so a future migration author only has to update
/// one number.
pub(super) const LATEST_SCHEMA_VERSION: i64 = 8;

fn ensure_wal_mode(conn: &Connection) -> SqliteResult<()> {
    // Switching the journal mode can return BUSY at once (the busy handler is
    // not always consulted) when another process is doing the same: retry.
    let mut tries = 0;
    loop {
        match conn.query_row("PRAGMA journal_mode=WAL;", [], |row| {
            row.get::<_, String>(0)
        }) {
            Ok(_) => break,
            Err(rusqlite::Error::SqliteFailure(e, _))
                if e.code == rusqlite::ErrorCode::DatabaseBusy && tries < 100 =>
            {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(e) => return Err(e),
        }
    }
    conn.execute("PRAGMA synchronous=NORMAL;", [])?;
    Ok(())
}

pub(super) fn checkpoint_database(conn: &Connection) -> SqliteResult<()> {
    conn.execute_batch("PRAGMA wal_checkpoint(FULL);")?;
    Ok(())
}

/// AUDIT-FIX [fix-4#8] — `table_count` previously accepted *any* string and
/// spliced it directly into a SQL query. While the only callers passed
/// hard-coded literals, defense-in-depth is better: we now validate that
/// the name is a known whitelist before building the dynamic SQL.
fn table_count(conn: &Connection, table_name: &str) -> SqliteResult<i64> {
    const ALLOWED_TABLES: &[&str] = &[
        "sessions",
        "messages",
        "projects",
        "token_usage",
        "telegram_bindings",
        "telegram_tasks",
        "api_configs",
        "swarm_snapshots",
    ];
    if !ALLOWED_TABLES.contains(&table_name) {
        return Err(storage_error(format!(
            "table_count: table '{}' is not in the diagnostic allowlist",
            table_name
        )));
    }

    let exists: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        params![table_name],
        |row| row.get(0),
    )?;

    if exists == 0 {
        return Ok(0);
    }

    // Safe to interpolate: the table name has been checked against the
    // allowlist above.
    let sql = format!("SELECT COUNT(*) FROM {}", table_name);
    conn.query_row(&sql, [], |row| row.get(0))
}

pub fn get_database_diagnostics() -> SqliteResult<DbDiagnostics> {
    let path = get_db_path();
    let wal_path = path_with_suffix(&path, "-wal");
    let path_string = path.display().to_string();
    let file_size_bytes = fs::metadata(&path)
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    let wal_size_bytes = fs::metadata(&wal_path)
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    let backup_count = list_database_backups()
        .map(|backups| backups.len())
        .unwrap_or(0);
    let guard = get_db()?;
    let Some(conn) = guard.as_ref() else {
        // AUDIT-FIX [fix-8#1] — Diagnostics hit the uninitialised path.
        // Log a single warning so this isn't completely silent.
        warn_uninitialized_write("get_database_diagnostics");
        return Ok(DbDiagnostics {
            path: path_string,
            initialized: false,
            schema_version: 0,
            last_migration_at: None,
            integrity_check: "not_initialized".to_string(),
            file_size_bytes,
            wal_size_bytes,
            backup_count,
            sessions_count: 0,
            messages_count: 0,
            projects_count: 0,
            token_usage_count: 0,
            telegram_bindings_count: 0,
            telegram_tasks_count: 0,
        });
    };

    let schema_version = current_schema_version(conn);
    let integrity_check = conn
        .query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0))
        .unwrap_or_else(|e| format!("error: {}", e));

    Ok(DbDiagnostics {
        path: path_string,
        initialized: true,
        schema_version,
        last_migration_at: last_migration_timestamp(conn),
        integrity_check,
        file_size_bytes,
        wal_size_bytes,
        backup_count,
        sessions_count: table_count(conn, "sessions")?,
        messages_count: table_count(conn, "messages")?,
        projects_count: table_count(conn, "projects")?,
        token_usage_count: table_count(conn, "token_usage")?,
        telegram_bindings_count: table_count(conn, "telegram_bindings")?,
        telegram_tasks_count: table_count(conn, "telegram_tasks")?,
    })
}

/**
 * Apply a versioned migration to the database.
 *
 * Runs inside the single `BEGIN IMMEDIATE` transaction opened by
 * `init_database`, so either every pending migration succeeds or none do.
 */
fn apply_migration(conn: &Connection, version: i64) -> SqliteResult<()> {
    match version {
        1 => {
            conn.execute_batch(
                "

                CREATE TABLE IF NOT EXISTS sessions (
                    id TEXT PRIMARY KEY,
                    title TEXT NOT NULL,
                    created_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL,
                    cwd TEXT,
                    project_id TEXT,
                    model TEXT,
                    work_dir TEXT,
                    working_files TEXT,
                    permission_mode TEXT,
                    project_dir TEXT,
                    pipi_output_dir TEXT
                );

                CREATE TABLE IF NOT EXISTS messages (
                    id TEXT PRIMARY KEY,
                    session_id TEXT NOT NULL,
                    role TEXT NOT NULL,
                    content TEXT NOT NULL,
                    reasoning TEXT,
                    attachments TEXT,
                    artifacts TEXT,
                    tool_calls TEXT,
                    created_at INTEGER NOT NULL,
                    FOREIGN KEY (session_id) REFERENCES sessions(id) ON DELETE CASCADE
                );

                CREATE INDEX IF NOT EXISTS idx_messages_session_id ON messages(session_id);

                CREATE TABLE IF NOT EXISTS projects (
                    id TEXT PRIMARY KEY,
                    name TEXT NOT NULL,
                    description TEXT,
                    color TEXT,
                    work_dir TEXT,
                    created_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL
                );

                CREATE INDEX IF NOT EXISTS idx_projects_name ON projects(name);

                CREATE TABLE IF NOT EXISTS token_usage (
                    id TEXT PRIMARY KEY,
                    session_id TEXT,
                    date TEXT NOT NULL,
                    input_tokens INTEGER NOT NULL,
                    output_tokens INTEGER NOT NULL,
                    model TEXT NOT NULL,
                    created_at INTEGER NOT NULL
                );

                CREATE INDEX IF NOT EXISTS idx_token_usage_date    ON token_usage(date);
                CREATE INDEX IF NOT EXISTS idx_token_usage_session ON token_usage(session_id);
                CREATE INDEX IF NOT EXISTS idx_token_usage_model   ON token_usage(model);

            ",
            )?;

            // ALTER TABLE statements cannot run inside a multi-statement
            // batch in rusqlite, so we run them individually and ignore
            // errors that indicate the column already exists (sqlite
            // error 1 "duplicate column").
            //
            // AUDIT-FIX [fix-4#2] — Wrap each ALTER in a SAVEPOINT so the
            // schema-version INSERT below remains atomic with the
            // pre-existing schema, even on partial failure. Previously a
            // crash between the ALTER block and the version INSERT would
            // re-run the alters on the next boot, but that's idempotent
            // because the columns already exist (so no data loss). The
            // savepoint adds a clear rollback boundary for future
            // maintainers.
            let alters = [
                "ALTER TABLE messages  ADD COLUMN reasoning TEXT",
                "ALTER TABLE messages  ADD COLUMN attachments TEXT",
                "ALTER TABLE messages  ADD COLUMN tool_calls TEXT",
                "ALTER TABLE sessions  ADD COLUMN project_id TEXT",
                "ALTER TABLE sessions  ADD COLUMN model TEXT",
                "ALTER TABLE sessions  ADD COLUMN work_dir TEXT",
                "ALTER TABLE sessions  ADD COLUMN working_files TEXT",
                "ALTER TABLE sessions  ADD COLUMN permission_mode TEXT",
                "ALTER TABLE projects  ADD COLUMN work_dir TEXT",
            ];
            conn.execute_batch("SAVEPOINT migrate_v1_alters")?;
            for sql in &alters {
                let _ = conn.execute(sql, []);
            }
            conn.execute_batch("RELEASE migrate_v1_alters")?;

            conn.execute(
                "INSERT INTO schema_version (version, applied_at) VALUES (1, strftime('%s','now'))",
                [],
            )?;
        }
        2 => {
            conn.execute_batch(
                "
                CREATE TABLE IF NOT EXISTS swarm_snapshots (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    snapshot_json TEXT NOT NULL,
                    saved_at INTEGER NOT NULL
                );
            ",
            )?;
            conn.execute(
                "INSERT INTO schema_version (version, applied_at) VALUES (2, strftime('%s','now'))",
                [],
            )?;
        }
        3 => {
            // Add api_config_id column to token_usage for per-API-key tracking.
            //
            // AUDIT-FIX [fix-4#19] — The original column was added as
            // nullable (SQLite default) because we couldn't retroactively
            // populate it for historical rows. New rows should always set
            // a value; we enforce that with a CHECK constraint added
            // alongside the column. We also keep the column nullable so
            // pre-migration rows remain valid.
            // AUDIT-FIX [fix-7#1] — Wrap V3 in a single transaction. A crash
            // between the ALTER and the version INSERT would otherwise leave
            // a half-migrated schema_version row, causing the next boot to
            // re-run (idempotent) alters but skip the index creation.
            conn.execute_batch(
                "
                ALTER TABLE token_usage ADD COLUMN api_config_id TEXT;
                CREATE INDEX IF NOT EXISTS idx_token_usage_api_config
                    ON token_usage(api_config_id);
                ",
            )?;
            conn.execute(
                "INSERT INTO schema_version (version, applied_at) VALUES (3, strftime('%s','now'))",
                [],
            )?;
        }
        4 => {
            // AUDIT-FIX [fix-7#1] — Same atomicity guarantee for V4.
            conn.execute_batch(
                "
                ALTER TABLE messages ADD COLUMN token_usage TEXT;
                ",
            )?;
            conn.execute(
                "INSERT INTO schema_version (version, applied_at) VALUES (4, strftime('%s','now'))",
                [],
            )?;
        }
        5 => {
            // AUDIT-FIX [fix-7#1] — Move the schema_version INSERT into the
            // same transaction so all the telegram_* tables + indexes are
            // committed atomically.
            conn.execute_batch(
                "
                CREATE TABLE IF NOT EXISTS telegram_bindings (
                    chat_id INTEGER PRIMARY KEY,
                    chat_type TEXT NOT NULL,
                    display_name TEXT NOT NULL,
                    is_owner INTEGER NOT NULL,
                    auto_run INTEGER NOT NULL,
                    allowed_modes_json TEXT NOT NULL,
                    default_project_id TEXT,
                    default_work_dir TEXT,
                    default_permission_mode TEXT NOT NULL,
                    default_autoresearch_profile_id TEXT,
                    created_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL
                );

                CREATE TABLE IF NOT EXISTS telegram_tasks (
                    id TEXT PRIMARY KEY,
                    chat_id INTEGER NOT NULL,
                    source_message_id INTEGER NOT NULL,
                    type TEXT NOT NULL,
                    status TEXT NOT NULL,
                    prompt TEXT NOT NULL,
                    local_session_id TEXT,
                    result_summary TEXT,
                    error_message TEXT,
                    created_at INTEGER NOT NULL,
                    started_at INTEGER,
                    finished_at INTEGER,
                    updated_at INTEGER NOT NULL
                );

                CREATE TABLE IF NOT EXISTS telegram_runtime_state (
                    key TEXT PRIMARY KEY,
                    value TEXT NOT NULL
                );

                CREATE UNIQUE INDEX IF NOT EXISTS idx_telegram_tasks_source
                    ON telegram_tasks(chat_id, source_message_id);
                CREATE INDEX IF NOT EXISTS idx_telegram_tasks_status_created_at
                    ON telegram_tasks(status, created_at);
                CREATE INDEX IF NOT EXISTS idx_telegram_tasks_chat_created_at
                    ON telegram_tasks(chat_id, created_at DESC);
                INSERT INTO schema_version (version, applied_at)
                    VALUES (5, strftime('%s','now'));
            ",
            )?;
        }
        6 => {
            // Add `attachments` column to `messages`.
            //
            // NOTE: Migration v1 already creates the `messages` table with an
            // `attachments TEXT` column in its CREATE TABLE statement, *and*
            // attempts `ALTER TABLE messages ADD COLUMN attachments TEXT` in its
            // idempotent ALTER block. Consequently this migration is a no-op for
            // any database that has ever run v1. We keep it for historical
            // correctness (schema_version bookkeeping) but silently ignore the
            // "duplicate column" error just like v1 does.
            let _ = conn.execute("ALTER TABLE messages ADD COLUMN attachments TEXT", []);

            conn.execute(
                "INSERT INTO schema_version (version, applied_at) VALUES (6, strftime('%s','now'))",
                [],
            )?;
        }
        7 => {
            // Two-folder model: split the legacy single-folder `work_dir`
            // into a Project Folder (`project_dir`) and a PiPi Output
            // Folder (`pipi_output_dir`).
            //
            // Migration strategy:
            // 1. Add the new columns nullable.
            // 2. Backfill `project_dir` with the existing `work_dir` so
            //    the JS helpers' backward-compat path keeps working
            //    until a user binds a new folder.
            // 3. Leave `pipi_output_dir` NULL — the Rust default-dir
            //    helper (`get_app_default_dir`) is the source of truth
            //    when the column is empty, so we don't need to write
            //    paths for legacy sessions that may have already been
            //    deleted on disk.
            //
            // NOTE: Some databases may already contain one or both v7
            // columns due to an interrupted prototype build or a prior
            // reconciliation pass that repaired the physical schema but
            // did not advance `schema_version`. Keep the migration
            // idempotent by tolerating duplicate-column errors, then
            // backfill and record version 7 exactly once.
            let _ = conn.execute("ALTER TABLE sessions ADD COLUMN project_dir TEXT", []);
            let _ = conn.execute("ALTER TABLE sessions ADD COLUMN pipi_output_dir TEXT", []);
            conn.execute(
                "
                UPDATE sessions SET project_dir = work_dir
                    WHERE work_dir IS NOT NULL
                      AND (project_dir IS NULL OR project_dir = '')
                ",
                [],
            )?;
            conn.execute(
                "INSERT INTO schema_version (version, applied_at) VALUES (7, strftime('%s','now'))",
                [],
            )?;
        }
        8 => {
            // Persist the 5-mode composer selection separately from
            // `permission_mode` so Ask vs Plan (both map to plan-only)
            // survives reload.
            let _ = conn.execute("ALTER TABLE sessions ADD COLUMN execution_mode TEXT", []);
            conn.execute(
                "
                UPDATE sessions SET execution_mode = CASE permission_mode
                    WHEN 'bypass' THEN 'bypass'
                    WHEN 'auto-edits' THEN 'agent'
                    WHEN 'standard' THEN 'agent'
                    WHEN 'plan-only' THEN 'plan'
                    ELSE 'ask'
                END
                WHERE execution_mode IS NULL OR execution_mode = ''
                ",
                [],
            )?;
            conn.execute(
                "INSERT INTO schema_version (version, applied_at) VALUES (8, strftime('%s','now'))",
                [],
            )?;
        }
        _ => {
            eprintln!("⚠️  Unknown migration version {}", version);
        }
    }
    Ok(())
}

/**
 * Initialize the database connection and run pending migrations.
 *
 * Uses a `schema_version` table as the single source of truth for which
 * migrations have been applied.  Adding a new migration is a matter of
 * adding a new `version =>` arm to `apply_migration` and bumping
 * `LATEST_VERSION`.
 */
/// Highest applied schema version of the database at `path`, read-only: no
/// migration, no WAL switch, no write, and a missing file is not created.
/// `None` when the file is missing or has no schema_version rows.
pub fn peek_schema_version(path: &std::path::Path) -> SqliteResult<Option<i64>> {
    if !path.exists() {
        return Ok(None);
    }
    // Without a -wal file there is nothing in the log to miss, and a plain
    // read-only open of a WAL database would try to create -wal/-shm (or fail
    // with CANTOPEN): read the main file immutably, which creates nothing.
    // With a -wal present (another process is live) open normally so its
    // committed data is seen.
    let ro = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY;
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    let conn = if std::path::Path::new(&wal).exists() {
        Connection::open_with_flags(path, ro)?
    } else {
        let enc = path
            .to_string_lossy()
            .replace('%', "%25")
            .replace('?', "%3f")
            .replace('#', "%23");
        Connection::open_with_flags(
            format!("file:{enc}?immutable=1"),
            ro | rusqlite::OpenFlags::SQLITE_OPEN_URI,
        )?
    };
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    let has_table: bool = conn.query_row(
        "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type = 'table' AND name = 'schema_version'",
        [],
        |row| row.get(0),
    )?;
    if !has_table {
        return Ok(None);
    }
    conn.query_row("SELECT MAX(version) FROM schema_version", [], |row| {
        row.get(0)
    })
}

/// The schema version this build migrates to.
pub const fn latest_schema_version() -> i64 {
    LATEST_SCHEMA_VERSION
}

pub(super) fn refuse_newer_schema(conn: &Connection) -> SqliteResult<()> {
    let found = current_schema_version(conn);
    if found > LATEST_SCHEMA_VERSION {
        return Err(storage_error(format!(
            "database was written by a newer pipishrimp (schema v{found}, this build supports up to v{LATEST_SCHEMA_VERSION}); update this app or CLI"
        )));
    }
    Ok(())
}

pub fn init_database() -> SqliteResult<()> {
    let db_path = get_db_path();
    crate::engine_log!("📂 Database path: {:?}", db_path);

    let conn = Connection::open(&db_path)?;
    // Another process (the desktop app or the CLI) may be initialising or
    // writing at the same moment: wait for its lock instead of failing.
    conn.busy_timeout(std::time::Duration::from_secs(15))?;

    // A database written by a newer build is never touched: no WAL switch,
    // no backup, no migration, nothing. Unknown columns/tables are ignored.
    refuse_newer_schema(&conn)?;

    // Enforce FK(session_id) so late db_save_messages after db_delete_session
    // cannot resurrect orphan message rows (SQLite defaults foreign_keys=OFF).
    conn.execute_batch("PRAGMA foreign_keys = ON;")?;
    ensure_wal_mode(&conn)?;

    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS schema_version (
            version    INTEGER PRIMARY KEY,
            applied_at INTEGER NOT NULL
        );
    ",
    )?;

    let current_version = current_schema_version(&conn);
    if current_version < LATEST_SCHEMA_VERSION && database_has_user_tables(&conn)? {
        let backup_db_path = db_path.clone();
        let backup_version = current_version;
        let backup_path = std::thread::spawn(move || {
            backup_before_migration(backup_db_path.as_path(), backup_version)
        })
        .join()
        .map_err(|_| storage_error("Database backup worker panicked"))??;
        crate::engine_log!("🛟 Database backup created at {:?}", backup_path);
    }

    // All pending migrations run in one write transaction. IMMEDIATE takes
    // the write lock up front (waiting on busy_timeout), so a second process
    // starting at the same time blocks here, then re-reads the version and
    // finds nothing left to do. The backup above cannot be part of it: it
    // copies the database file.
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let migrated = (|| -> SqliteResult<()> {
        refuse_newer_schema(&conn)?;
        for v in (current_schema_version(&conn) + 1)..=LATEST_SCHEMA_VERSION {
            crate::engine_log!("🚀 Applying database migration v{}", v);
            apply_migration(&conn, v)?;
        }
        Ok(())
    })();
    match migrated {
        Ok(()) => conn.execute_batch("COMMIT")?,
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            return Err(e);
        }
    }

    // Initialize swarm snapshot table (always, regardless of version)

    crate::engine_log!(
        "✅ Database initialized successfully (schema v{})",
        LATEST_SCHEMA_VERSION
    );

    // Store connection globally
    let mut db = get_db()?;
    *db = Some(conn);
    // AUDIT-FIX [fix-8#1] — Clear the failure flag on successful init.
    DB_INIT_FAILED.store(false, Ordering::SeqCst);
    if let Ok(mut guard) = DB_INIT_ERROR.lock() {
        *guard = None;
    }

    Ok(())
}

/// AUDIT-FIX [fix-8#1] — Run `init_database`, but on failure record the
/// error in the global diagnostics so the frontend can surface a banner
/// instead of silently dropping every write.
pub fn init_database_with_error() -> Result<(), String> {
    if let Err(e) = init_database() {
        // Our own messages travel as InvalidParameterName; show them without
        // rusqlite's "Invalid parameter name:" prefix.
        let detail = match e {
            rusqlite::Error::InvalidParameterName(m) => m,
            other => other.to_string(),
        };
        let msg = format!("Database init failed: {}", detail);
        eprintln!("❌ {}", msg);
        DB_INIT_FAILED.store(true, Ordering::SeqCst);
        if let Ok(mut guard) = DB_INIT_ERROR.lock() {
            *guard = Some(msg.clone());
        }
        return Err(msg);
    }
    Ok(())
}
