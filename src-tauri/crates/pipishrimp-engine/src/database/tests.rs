use super::schema::LATEST_SCHEMA_VERSION;
use super::*;
use once_cell::sync::Lazy;
use std::sync::Mutex;

static TEST_ENV_LOCK: Lazy<Mutex<()>> = Lazy::new(|| Mutex::new(()));

fn with_temp_data_dir(test_fn: impl FnOnce(&Path)) {
    let _guard = TEST_ENV_LOCK.lock().expect("test env lock poisoned");
    let temp_dir =
        std::env::temp_dir().join(format!("pipi-shrimp-db-tests-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&temp_dir).expect("create temp data dir");
    std::env::set_var("PIPI_SHRIMP_DATA_DIR", &temp_dir);

    test_fn(&temp_dir);

    std::env::remove_var("PIPI_SHRIMP_DATA_DIR");
    fs::remove_dir_all(&temp_dir).expect("remove temp data dir");
}

#[test]
fn backup_sibling_prefix() {
    with_temp_data_dir(|_| {
        let backup_dir = get_backup_directory().expect("backup dir");
        let backup_dir = backup_dir.canonicalize().expect("canonicalize backup dir");

        // Accepted: real file under the managed backup directory.
        let inside = backup_dir.join("db-20240101-000000-v1.sqlite");
        fs::write(&inside, b"ok").expect("write inside backup");
        let accepted = validate_backup_path(&inside);
        assert!(
            accepted.is_ok(),
            "path under backup dir must be accepted: {:?}",
            accepted
        );

        // Rejected: sibling-prefix escape (`backups-evil/...`).
        let parent = backup_dir.parent().expect("backup parent");
        let evil_dir = parent.join(format!(
            "{}-evil",
            backup_dir
                .file_name()
                .and_then(|n| n.to_str())
                .expect("backup dir name")
        ));
        fs::create_dir_all(&evil_dir).expect("create evil sibling dir");
        let evil = evil_dir.join("db-evil.sqlite");
        fs::write(&evil, b"evil").expect("write evil backup");
        let rejected = validate_backup_path(&evil);
        assert!(
            rejected.is_err(),
            "sibling-prefix path must be rejected; got {:?}",
            rejected
        );
        let err = rejected.unwrap_err().to_string();
        assert!(
            err.contains("outside the managed backup directory"),
            "unexpected error message: {err}"
        );
    });
}

#[test]
fn backup_before_migration_creates_expected_backup_file() {
    with_temp_data_dir(|temp_dir| {
        let db_path = temp_dir.join("data.db");
        fs::write(&db_path, b"sqlite-backup-test").expect("write source db");

        let backup_path = backup_before_migration(&db_path, 7).expect("create backup");
        let backup_name = backup_path
            .file_name()
            .and_then(|name| name.to_str())
            .expect("backup file name");

        assert!(backup_path.exists());
        assert!(backup_name.starts_with("db-"));
        assert!(backup_name.ends_with("-v7.sqlite"));
        assert_eq!(
            fs::read(&backup_path).expect("read backup"),
            b"sqlite-backup-test"
        );
    });
}

#[test]
fn rotate_backups_keeps_only_latest_ten_entries() {
    with_temp_data_dir(|_| {
        let backup_dir = get_backup_directory().expect("backup dir");

        for index in 0..12 {
            let backup_name = format!("db-20240101-0000{:02}-v{}.sqlite", index, index);
            fs::write(backup_dir.join(&backup_name), format!("backup-{index}"))
                .expect("write backup fixture");
        }

        rotate_backups(&backup_dir, 10).expect("rotate backups");

        let backups = list_database_backups().expect("list backups");
        assert_eq!(backups.len(), 10);
        assert!(backups
            .iter()
            .all(|backup| !backup.name.ends_with("-v0.sqlite")));
        assert!(backups
            .iter()
            .all(|backup| !backup.name.ends_with("-v1.sqlite")));
    });
}

const V7_SEED: &str = "
    CREATE TABLE schema_version (version INTEGER PRIMARY KEY, applied_at INTEGER NOT NULL);
    INSERT INTO schema_version (version, applied_at) VALUES (1,1),(2,2),(3,3),(4,4),(5,5),(6,6),(7,7);
    CREATE TABLE sessions (
        id TEXT PRIMARY KEY, title TEXT NOT NULL, created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL, cwd TEXT, project_id TEXT, model TEXT,
        work_dir TEXT, working_files TEXT, permission_mode TEXT,
        project_dir TEXT, pipi_output_dir TEXT);
    INSERT INTO sessions (id, title, created_at, updated_at, permission_mode)
        VALUES ('s1', 'Chat 1', 1, 1, 'plan-only');
";

fn column_names(conn: &Connection, table: &str) -> Vec<String> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .expect("table_info");
    let names = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .expect("query")
        .filter_map(|r| r.ok())
        .collect();
    names
}

fn schema_rows(conn: &Connection) -> i64 {
    conn.query_row("SELECT COUNT(*) FROM schema_version", [], |r| r.get(0))
        .expect("count")
}

#[test]
fn newer_schema_database_is_refused_and_left_byte_identical() {
    with_temp_data_dir(|dir| {
        let db_path = get_db_path();
        {
            let conn = Connection::open(&db_path).expect("open");
            conn.execute_batch(V7_SEED).expect("seed");
            conn.execute_batch(
                "INSERT INTO schema_version (version, applied_at) VALUES (8,8),(9,9);
                 ALTER TABLE sessions ADD COLUMN from_the_future TEXT;",
            )
            .expect("seed newer");
        }
        let before = fs::read(&db_path).expect("read before");

        let err = init_database().expect_err("newer schema must be refused");
        let text = err.to_string();
        assert!(text.contains("newer pipishrimp"), "{text}");
        assert!(
            text.contains("schema v9") && text.contains("up to v8"),
            "{text}"
        );
        let shown = init_database_with_error().expect_err("with_error also refuses");
        assert!(shown.starts_with("Database init failed: database was written by a newer"));

        assert_eq!(before, fs::read(&db_path).expect("read after"));
        assert!(
            !dir.join("backups").exists(),
            "no backup/rotation may happen"
        );
        let conn = Connection::open(&db_path).expect("reopen");
        assert_eq!(schema_rows(&conn), 9);
        assert!(column_names(&conn, "sessions").contains(&"from_the_future".to_string()));
    });
}

#[test]
fn restoring_the_oldest_kept_backup_survives_the_rotation_its_own_safety_backup_causes() {
    with_temp_data_dir(|dir| {
        init_database().expect("init");
        let backups = dir.join("backups");
        fs::create_dir_all(&backups).expect("mkdir");
        // as many backups as are kept: the next one taken pushes the oldest out
        let mut oldest = None;
        for i in 0..10 {
            let p = backups.join(format!("db-1999010{i}000000000-v1.sqlite"));
            let conn = Connection::open(&p).expect("open backup");
            conn.execute_batch(&format!(
                "CREATE TABLE schema_version (version INTEGER, applied_at INTEGER);
                 INSERT INTO schema_version VALUES (1, 1);
                 CREATE TABLE marker (id INTEGER); INSERT INTO marker VALUES ({i});"
            ))
            .expect("seed");
            if i == 0 {
                oldest = Some(p);
            }
        }
        let oldest = oldest.unwrap();
        // the restore may fail at the migration of the tiny fixture; what matters is that the
        // restored file got into place before the old backup was rotated away
        let _ = restore_database_from_backup(&oldest);
        let conn = Connection::open(get_db_path()).expect("live db exists after the restore");
        let id: i64 = conn
            .query_row("SELECT id FROM marker", [], |r| r.get(0))
            .expect("the restored content is there");
        assert_eq!(id, 0);
        assert!(!path_with_suffix(&get_db_path(), ".restore-tmp").exists());
    });
}

#[test]
fn restoring_a_newer_backup_is_refused_before_touching_the_live_db() {
    with_temp_data_dir(|dir| {
        init_database().expect("init");
        let db_path = get_db_path();
        let backup = dir.join("backups").join("db-1-v9.sqlite");
        fs::create_dir_all(backup.parent().unwrap()).expect("mkdir");
        {
            let conn = Connection::open(&backup).expect("open backup");
            conn.execute_batch(
                "CREATE TABLE schema_version (version INTEGER, applied_at INTEGER);
                 INSERT INTO schema_version VALUES (9, 9);",
            )
            .expect("seed backup");
        }
        let err = restore_database_from_backup(&backup).expect_err("must refuse");
        assert!(err.to_string().contains("newer pipishrimp"), "{err}");
        assert!(db_path.exists());
        assert!(get_db().expect("db").is_some(), "connection kept");
    });
}

#[test]
fn unknown_extra_column_survives_init() {
    with_temp_data_dir(|_| {
        {
            let conn = Connection::open(get_db_path()).expect("open");
            conn.execute_batch(V7_SEED).expect("seed");
            conn.execute_batch("ALTER TABLE sessions ADD COLUMN goal_json TEXT;")
                .expect("extra column");
        }
        init_database().expect("init");
        let conn = Connection::open(get_db_path()).expect("reopen");
        let cols = column_names(&conn, "sessions");
        assert!(cols.contains(&"goal_json".to_string()));
        assert!(cols.contains(&"execution_mode".to_string()), "v8 applied");
        assert_eq!(schema_rows(&conn), 8);
    });
}

#[test]
fn older_v7_database_migrates_to_latest_and_latest_reopens() {
    with_temp_data_dir(|_| {
        {
            let conn = Connection::open(get_db_path()).expect("open");
            conn.execute_batch(V7_SEED).expect("seed");
        }
        init_database().expect("migrate v7 -> v8");
        init_database().expect("reopen at latest");
        let conn = Connection::open(get_db_path()).expect("reopen");
        assert_eq!(schema_rows(&conn), 8);
        let mode: String = conn
            .query_row(
                "SELECT execution_mode FROM sessions WHERE id='s1'",
                [],
                |r| r.get(0),
            )
            .expect("mode");
        assert_eq!(mode, "plan");
    });
}

#[test]
fn two_threads_initialising_a_fresh_database_both_succeed() {
    with_temp_data_dir(|_| {
        let handles: Vec<_> = (0..2).map(|_| std::thread::spawn(init_database)).collect();
        for h in handles {
            h.join().expect("join").expect("init");
        }
        let conn = Connection::open(get_db_path()).expect("reopen");
        assert_eq!(schema_rows(&conn), LATEST_SCHEMA_VERSION);
        assert!(column_names(&conn, "sessions").contains(&"execution_mode".to_string()));
    });
}

#[test]
fn init_waits_for_a_foreign_write_lock_then_succeeds() {
    with_temp_data_dir(|_| {
        let db_path = get_db_path();
        let holder = Connection::open(&db_path).expect("open");
        holder
            .execute_batch(
                "PRAGMA journal_mode=WAL;
                 CREATE TABLE schema_version (version INTEGER PRIMARY KEY, applied_at INTEGER NOT NULL);
                 BEGIN IMMEDIATE;",
            )
            .expect("hold write lock");
        let started = std::time::Instant::now();
        let waiter = std::thread::spawn(init_database);
        std::thread::sleep(std::time::Duration::from_secs(2));
        holder.execute_batch("COMMIT").expect("release");
        waiter.join().expect("join").expect("init after wait");
        assert!(started.elapsed() >= std::time::Duration::from_secs(2));
        assert_eq!(schema_rows(&holder), LATEST_SCHEMA_VERSION);
    });
}

/// Soak knife 2: mid-tool orphan rows must survive process-restart stand-in
/// (drop global connection + reopen same data dir). Sibling session intact.
/// Does not fault-inject mid-COMMIT WAL tear — that remains deferred.
#[test]
fn orphan_messages_survive_db_reopen_after_mid_tool() {
    with_temp_data_dir(|_temp_dir| {
        {
            let mut guard = DATABASE.lock().expect("db lock");
            *guard = None;
        }
        init_database().expect("init database");

        let session_a = DbSession {
            id: "sess-crash-a".to_string(),
            title: "crash A".to_string(),
            created_at: 1,
            updated_at: 1,
            cwd: None,
            project_id: None,
            model: None,
            work_dir: None,
            working_files: None,
            permission_mode: None,
            project_dir: None,
            pipi_output_dir: None,
            execution_mode: None,
        };
        let session_b = DbSession {
            id: "sess-crash-b".to_string(),
            title: "crash B".to_string(),
            created_at: 1,
            updated_at: 1,
            cwd: None,
            project_id: None,
            model: None,
            work_dir: None,
            working_files: None,
            permission_mode: None,
            project_dir: None,
            pipi_output_dir: None,
            execution_mode: None,
        };
        save_session(&session_a).expect("save A");
        save_session(&session_b).expect("save B");

        // Mid-tool orphan on A (tool_calls, no matching result row).
        let orphan_a = DbMessage {
            id: "a-assistant-orphan".to_string(),
            session_id: "sess-crash-a".to_string(),
            role: "assistant".to_string(),
            content: "calling barrier".to_string(),
            reasoning: None,
            attachments: None,
            artifacts: None,
            tool_calls: Some(
                r#"[{"id":"tc-crash-a","name":"test_barrier_tool","arguments":"{}"}]"#.to_string(),
            ),
            token_usage: None,
            created_at: 2,
        };
        let clean_b = DbMessage {
            id: "b-user".to_string(),
            session_id: "sess-crash-b".to_string(),
            role: "user".to_string(),
            content: "hello B".to_string(),
            reasoning: None,
            attachments: None,
            artifacts: None,
            tool_calls: None,
            token_usage: None,
            created_at: 2,
        };
        save_messages(&[orphan_a.clone(), clean_b.clone()]).expect("save mid-tool batch");

        let before_a = get_messages_for_session("sess-crash-a").expect("load A before");
        assert_eq!(before_a.len(), 1);
        assert!(
            before_a[0]
                .tool_calls
                .as_ref()
                .map(|t| t.contains("tc-crash-a"))
                .unwrap_or(false),
            "A must persist orphan tool_calls before reopen"
        );

        // Simulate process death: drop connection (do not delete DB files).
        {
            let mut guard = DATABASE.lock().expect("db lock");
            *guard = None;
        }

        // Reopen same PIPI_SHRIMP_DATA_DIR (WAL recovery / restart stand-in).
        init_database().expect("re-init database after crash");

        let after_a = get_messages_for_session("sess-crash-a").expect("load A after reopen");
        assert_eq!(after_a.len(), 1, "A orphan row must survive reopen");
        assert_eq!(after_a[0].id, "a-assistant-orphan");
        assert!(
            after_a[0]
                .tool_calls
                .as_ref()
                .map(|t| t.contains("tc-crash-a") && t.contains("test_barrier_tool"))
                .unwrap_or(false),
            "A tool_calls payload must survive reopen for hydrate to terminalize"
        );

        let after_b = get_messages_for_session("sess-crash-b").expect("load B after reopen");
        assert_eq!(after_b.len(), 1);
        assert_eq!(after_b[0].content, "hello B");
        assert!(
            after_b[0].tool_calls.is_none(),
            "B must not gain A's orphan tool_calls across reopen"
        );
    });
}

#[test]
fn delete_session_then_late_save_messages_does_not_resurrect() {
    with_temp_data_dir(|_| {
        {
            let mut guard = DATABASE.lock().expect("db lock");
            *guard = None;
        }
        init_database().expect("init database");

        let session = DbSession {
            id: "sess-del".to_string(),
            title: "dying".to_string(),
            created_at: 1,
            updated_at: 1,
            cwd: None,
            project_id: None,
            model: None,
            work_dir: None,
            working_files: None,
            permission_mode: None,
            project_dir: None,
            pipi_output_dir: None,
            execution_mode: None,
        };
        save_session(&session).expect("save session");
        save_message(&DbMessage {
            id: "m1".to_string(),
            session_id: "sess-del".to_string(),
            role: "assistant".to_string(),
            content: "calling".to_string(),
            reasoning: None,
            attachments: None,
            artifacts: None,
            tool_calls: Some(r#"[{"id":"tc-del"}]"#.to_string()),
            token_usage: None,
            created_at: 1,
        })
        .expect("save message");

        delete_session("sess-del").expect("delete session");
        assert!(
            get_messages_for_session("sess-del")
                .expect("load")
                .is_empty(),
            "messages must be gone after delete_session"
        );

        let late = DbMessage {
            id: "m-late".to_string(),
            session_id: "sess-del".to_string(),
            role: "assistant".to_string(),
            content: "resurrected cancel notice".to_string(),
            reasoning: None,
            attachments: None,
            artifacts: None,
            tool_calls: None,
            token_usage: None,
            created_at: 99,
        };

        let bulk = save_messages(std::slice::from_ref(&late));
        assert!(
            bulk.is_err(),
            "late db_save_messages must fail FK when session is deleted; got {:?}",
            bulk
        );
        assert!(
            get_messages_for_session("sess-del")
                .expect("load after bulk")
                .is_empty(),
            "late save_messages must not resurrect rows"
        );

        let single = save_message(&late);
        assert!(
            single.is_err(),
            "late db_save_message must fail FK when session is deleted; got {:?}",
            single
        );
        assert!(
            get_messages_for_session("sess-del")
                .expect("load after single")
                .is_empty(),
            "late save_message must not resurrect rows"
        );

        // Sibling session remains writable.
        let keep = DbSession {
            id: "sess-keep".to_string(),
            title: "keep".to_string(),
            created_at: 1,
            updated_at: 1,
            cwd: None,
            project_id: None,
            model: None,
            work_dir: None,
            working_files: None,
            permission_mode: None,
            project_dir: None,
            pipi_output_dir: None,
            execution_mode: None,
        };
        save_session(&keep).expect("save sibling session");
        save_message(&DbMessage {
            id: "m-keep".to_string(),
            session_id: "sess-keep".to_string(),
            role: "user".to_string(),
            content: "keep me".to_string(),
            reasoning: None,
            attachments: None,
            artifacts: None,
            tool_calls: None,
            token_usage: None,
            created_at: 1,
        })
        .expect("save sibling message");
        let kept = get_messages_for_session("sess-keep").expect("load sibling");
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].content, "keep me");
    });
}

#[test]
fn updating_a_session_keeps_its_messages() {
    with_temp_data_dir(|_| {
        {
            let mut guard = DATABASE.lock().expect("db lock");
            *guard = None;
        }
        init_database().expect("init database");

        let mut session = DbSession {
            id: "sess-update".to_string(),
            title: "Chat 1".to_string(),
            created_at: 1,
            updated_at: 1,
            cwd: None,
            project_id: None,
            model: None,
            work_dir: None,
            working_files: None,
            permission_mode: None,
            project_dir: None,
            pipi_output_dir: None,
            execution_mode: None,
        };
        save_session(&session).expect("save session");
        save_message(&DbMessage {
            id: "m-keep".to_string(),
            session_id: "sess-update".to_string(),
            role: "user".to_string(),
            content: "hello".to_string(),
            reasoning: None,
            attachments: None,
            artifacts: None,
            tool_calls: None,
            token_usage: None,
            created_at: 2,
        })
        .expect("save message");

        // e.g. binding a project folder re-saves the whole session row.
        session.project_dir = Some("/tmp/project".to_string());
        session.updated_at = 3;
        save_session(&session).expect("re-save session");

        let messages = get_messages_for_session("sess-update").expect("load messages");
        assert_eq!(
            messages.len(),
            1,
            "session update must not cascade-delete messages"
        );
        let stored = get_all_sessions()
            .expect("load sessions")
            .into_iter()
            .find(|s| s.id == "sess-update")
            .expect("session exists");
        assert_eq!(stored.project_dir.as_deref(), Some("/tmp/project"));
        assert_eq!(stored.updated_at, 3);
    });
}

#[test]
fn research_experiment_folders_are_recognised_exactly() {
    for hidden in [
        "/r/.pipishrimp/research/wt/exp-1",
        "/r/.pipishrimp/research/wt/baseline",
        "C:\\r\\.pipishrimp\\research\\wt\\exp-2",
    ] {
        assert!(is_research_experiment_folder(hidden), "{hidden}");
    }
    for shown in [
        "/r/.pipishrimp/research/log",
        "/tmp/p",
        "/r/wt/exp-1",
        "/r/.pipishrimp/research/wt",
        "/r/.pipishrimp/research/wt/",
        "/r/.pipishrimp/research/wtx/exp-1",
    ] {
        assert!(!is_research_experiment_folder(shown), "{shown}");
    }
}

#[test]
fn hidden_automation_session_matches_any_of_the_three_folders() {
    let base = DbSession {
        id: "s".to_string(),
        title: "t".to_string(),
        created_at: 1,
        updated_at: 1,
        cwd: None,
        project_id: None,
        model: None,
        work_dir: None,
        working_files: None,
        permission_mode: None,
        project_dir: None,
        pipi_output_dir: None,
        execution_mode: None,
    };
    let exp = Some("/r/.pipishrimp/research/wt/exp-1".to_string());
    assert!(!is_hidden_automation_session(&base));
    let mut s = base.clone();
    s.cwd = exp.clone();
    assert!(is_hidden_automation_session(&s));
    let mut s = base.clone();
    s.work_dir = exp.clone();
    assert!(is_hidden_automation_session(&s));
    let mut s = base.clone();
    s.project_dir = exp.clone();
    assert!(is_hidden_automation_session(&s));
    // precedence project_dir > work_dir > cwd (same as the core's SessionMeta.project_folder): a real
    // project whose cwd happens to be a research worktree is NOT hidden
    let mut s = base.clone();
    s.project_dir = Some("/tmp/p".to_string());
    s.cwd = exp.clone();
    assert!(!is_hidden_automation_session(&s));
    let mut s = base.clone();
    s.work_dir = Some("/tmp/p".to_string());
    s.cwd = exp;
    assert!(!is_hidden_automation_session(&s));
    let mut s = base;
    s.project_dir = Some("/tmp/p".to_string());
    assert!(!is_hidden_automation_session(&s));
}

#[test]
fn visible_sessions_drops_only_the_hidden_ones_and_keeps_order() {
    let mk = |id: &str, folder: &str| DbSession {
        id: id.to_string(),
        title: "t".to_string(),
        created_at: 1,
        updated_at: 1,
        cwd: Some(folder.to_string()),
        project_id: None,
        model: None,
        work_dir: None,
        working_files: None,
        permission_mode: None,
        project_dir: None,
        pipi_output_dir: None,
        execution_mode: None,
    };
    let all = vec![
        mk("a", "/tmp/p"),
        mk("b", "/r/.pipishrimp/research/wt/exp-1"),
        mk("c", "/r/.pipishrimp/research/wt"),
        mk("d", "C:\\r\\.pipishrimp\\research\\wt\\exp-2"),
    ];
    let ids: Vec<String> = visible_sessions(all).into_iter().map(|s| s.id).collect();
    assert_eq!(ids, ["a", "c"]);
}

#[test]
fn backup_contains_rows_that_only_live_in_the_wal() {
    with_temp_data_dir(|temp_dir| {
        let db_path = temp_dir.join("data.db");
        let writer = Connection::open(&db_path).expect("open");
        writer
            .execute_batch(
                "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
                 CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT);
                 INSERT INTO t (v) VALUES ('only-in-wal');",
            )
            .expect("write");
        // An open read transaction keeps a checkpoint from moving the rows.
        let reader = Connection::open(&db_path).expect("reader");
        reader
            .execute_batch("BEGIN; SELECT COUNT(*) FROM t;")
            .expect("reader txn");
        let wal_len = fs::metadata(path_with_suffix(&db_path, "-wal"))
            .expect("wal")
            .len();
        assert!(wal_len > 0, "the rows must still be in the WAL");

        let backup_path = backup_before_migration(&db_path, 8).expect("backup");

        let copy =
            Connection::open_with_flags(&backup_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .expect("open backup alone");
        let v: String = copy
            .query_row("SELECT v FROM t", [], |r| r.get(0))
            .expect("row in backup");
        assert_eq!(v, "only-in-wal");
        drop(reader);
    });
}

#[test]
fn two_backups_of_one_version_get_different_names() {
    with_temp_data_dir(|temp_dir| {
        let db_path = temp_dir.join("data.db");
        fs::write(&db_path, b"not sqlite").expect("write source db");
        let a = backup_before_migration(&db_path, 7).expect("first");
        let b = backup_before_migration(&db_path, 7).expect("second");
        assert_ne!(a, b);
        assert!(a.exists() && b.exists());
        assert_eq!(list_database_backups().expect("list").len(), 2);
    });
}

#[test]
fn peek_schema_version_is_read_only() {
    with_temp_data_dir(|temp_dir| {
        let db_path = temp_dir.join("data.db");
        assert_eq!(peek_schema_version(&db_path).expect("missing"), None);
        assert!(!db_path.exists(), "peek must not create the database");

        {
            let conn = Connection::open(&db_path).expect("open");
            conn.execute_batch(V7_SEED).expect("seed");
            conn.execute_batch("INSERT INTO schema_version (version, applied_at) VALUES (8,8);")
                .expect("v8");
        }
        let before = fs::read(&db_path).expect("read");
        assert_eq!(peek_schema_version(&db_path).expect("v8"), Some(8));
        assert_eq!(fs::read(&db_path).expect("read"), before, "byte-identical");
        assert!(!path_with_suffix(&db_path, "-wal").exists());

        Connection::open(&db_path)
            .expect("open")
            .execute_batch("INSERT INTO schema_version (version, applied_at) VALUES (99,99);")
            .expect("newer");
        assert_eq!(peek_schema_version(&db_path).expect("newer"), Some(99));
        assert!(99 > latest_schema_version());

        // A WAL database with no -wal/-shm left behind is still readable and
        // peeking creates nothing.
        let walp = temp_dir.join("wal.db");
        {
            let conn = Connection::open(&walp).expect("open");
            conn.pragma_update(None, "journal_mode", "WAL")
                .expect("wal");
            conn.execute_batch(
                "CREATE TABLE schema_version (version INTEGER, applied_at INTEGER);
                 INSERT INTO schema_version VALUES (5,5);",
            )
            .expect("seed");
        }
        let _ = fs::remove_file(path_with_suffix(&walp, "-wal"));
        let _ = fs::remove_file(path_with_suffix(&walp, "-shm"));
        assert_eq!(peek_schema_version(&walp).expect("wal"), Some(5));
        assert!(!path_with_suffix(&walp, "-wal").exists());
        assert!(!path_with_suffix(&walp, "-shm").exists());

        let empty = temp_dir.join("empty.db");
        Connection::open(&empty)
            .expect("open")
            .execute_batch("CREATE TABLE x (a INTEGER);")
            .expect("x");
        assert_eq!(peek_schema_version(&empty).expect("no table"), None);
    });
}

fn assert_closed_write(name: &str, result: rusqlite::Result<()>) {
    let text = result.expect_err(name).to_string();
    assert!(
        text.contains("not initialized"),
        "{name} must not report success when the database is closed, got {text}"
    );
}

fn closed_session(id: &str) -> DbSession {
    DbSession {
        id: id.to_string(),
        title: "t".to_string(),
        created_at: 1,
        updated_at: 1,
        cwd: None,
        project_id: None,
        model: None,
        work_dir: None,
        working_files: None,
        permission_mode: None,
        project_dir: None,
        pipi_output_dir: None,
        execution_mode: None,
    }
}

#[test]
fn writes_fail_when_the_database_is_closed_and_reads_stay_empty() {
    with_temp_data_dir(|_| {
        {
            let mut guard = DATABASE.lock().expect("db lock");
            *guard = None;
        }

        assert_closed_write("save_session", save_session(&closed_session("s")));
        assert_closed_write(
            "save_message",
            save_message(&DbMessage {
                id: "m".to_string(),
                session_id: "s".to_string(),
                role: "user".to_string(),
                content: "c".to_string(),
                reasoning: None,
                attachments: None,
                artifacts: None,
                tool_calls: None,
                token_usage: None,
                created_at: 1,
            }),
        );
        assert_closed_write(
            "save_messages",
            save_messages(&[DbMessage {
                id: "m2".to_string(),
                session_id: "s".to_string(),
                role: "user".to_string(),
                content: "c".to_string(),
                reasoning: None,
                attachments: None,
                artifacts: None,
                tool_calls: None,
                token_usage: None,
                created_at: 2,
            }]),
        );
        // Nothing was going to be written.
        save_messages(&[]).expect("empty batch");
        delete_messages_by_ids(&[]).expect("empty delete");

        assert_closed_write("delete_session", delete_session("s"));
        assert_closed_write("delete_message", delete_message("m"));
        assert_closed_write(
            "delete_messages_by_ids",
            delete_messages_by_ids(&["m".to_string()]),
        );
        assert_closed_write("clear_messages", clear_messages_for_session("s"));
        assert_closed_write(
            "save_project",
            save_project(&DbProject {
                id: "p".to_string(),
                name: "n".to_string(),
                description: None,
                color: None,
                work_dir: None,
                created_at: 1,
                updated_at: 1,
            }),
        );
        assert_closed_write(
            "update_project",
            update_project(&DbProject {
                id: "p".to_string(),
                name: "n".to_string(),
                description: None,
                color: None,
                work_dir: None,
                created_at: 1,
                updated_at: 1,
            }),
        );
        assert_closed_write("delete_project", delete_project("p"));
        assert_closed_write(
            "save_token_usage",
            save_token_usage(&DbTokenUsage {
                id: "u".to_string(),
                session_id: None,
                date: "2026-01-01".to_string(),
                input_tokens: 1,
                output_tokens: 1,
                model: "m".to_string(),
                api_config_id: None,
                created_at: 1,
            }),
        );
        assert_closed_write("delete_all_token_usage", delete_all_token_usage());
        assert_closed_write(
            "save_telegram_binding",
            save_telegram_binding(&DbTelegramBinding {
                chat_id: 1,
                chat_type: "private".to_string(),
                display_name: "n".to_string(),
                is_owner: false,
                auto_run: false,
                allowed_modes_json: "[]".to_string(),
                default_project_id: None,
                default_work_dir: None,
                default_permission_mode: "standard".to_string(),
                default_autoresearch_profile_id: None,
                created_at: 1,
                updated_at: 1,
            }),
        );
        assert_closed_write(
            "save_telegram_task",
            save_telegram_task(&DbTelegramTask {
                id: "t".to_string(),
                chat_id: 1,
                source_message_id: 1,
                r#type: "prompt".to_string(),
                status: "queued".to_string(),
                prompt: "p".to_string(),
                local_session_id: None,
                result_summary: None,
                error_message: None,
                created_at: 1,
                started_at: None,
                finished_at: None,
                updated_at: 1,
            }),
        );
        assert_closed_write(
            "set_telegram_runtime_state",
            set_telegram_runtime_state("k", "v"),
        );

        assert!(get_all_sessions().expect("sessions").is_empty());
        assert!(get_all_projects().expect("projects").is_empty());
        assert!(get_messages_for_session("s").expect("messages").is_empty());
        assert!(get_telegram_binding(1).expect("binding").is_none());
        assert_eq!(get_total_token_stats(None).expect("totals"), (0, 0, 0));
    });
}

#[test]
fn export_keeps_rows_when_the_wal_checkpoint_is_busy() {
    with_temp_data_dir(|temp_dir| {
        {
            let mut guard = DATABASE.lock().expect("db lock");
            *guard = None;
        }
        init_database().expect("init");
        let db_path = get_db_path();
        // A read transaction opened before the insert holds an older snapshot, so
        // FULL cannot fold the new row into the main file. A plain copy misses it.
        let reader = Connection::open(&db_path).expect("reader");
        reader
            .execute_batch("BEGIN; SELECT COUNT(*) FROM sessions;")
            .expect("reader txn");
        {
            let guard = get_db().expect("db");
            let conn = guard.as_ref().expect("connection");
            conn.execute_batch("PRAGMA wal_autocheckpoint=0;")
                .expect("autocheckpoint");
            conn.execute(
                "INSERT INTO sessions (id, title, created_at, updated_at) VALUES ('only-wal', 't', 1, 1)",
                [],
            )
            .expect("insert");
        }

        {
            let guard = get_db().expect("db");
            let conn = guard.as_ref().expect("connection");
            conn.busy_timeout(std::time::Duration::from_millis(0))
                .expect("timeout");
            let busy: i64 = conn
                .query_row("PRAGMA wal_checkpoint(FULL)", [], |row| row.get(0))
                .expect("checkpoint");
            assert_eq!(busy, 1, "the reader must block the checkpoint");
        }

        let raw = temp_dir.join("raw-main.sqlite");
        fs::copy(&db_path, &raw).expect("copy main file");
        let raw_count: i64 = Connection::open(&raw)
            .ok()
            .and_then(|raw_conn| {
                raw_conn
                    .query_row(
                        "SELECT COUNT(*) FROM sessions WHERE id = 'only-wal'",
                        [],
                        |row| row.get(0),
                    )
                    .ok()
            })
            .unwrap_or(0);
        assert_eq!(raw_count, 0, "the new row must still be only in the WAL");

        let dest = temp_dir.join("export.sqlite");
        export_database_backup_file(&dest, None).expect("export");
        let exported: i64 = Connection::open(&dest)
            .expect("open export")
            .query_row(
                "SELECT COUNT(*) FROM sessions WHERE id = 'only-wal'",
                [],
                |row| row.get(0),
            )
            .expect("exported row");
        assert_eq!(exported, 1);
        drop(reader);
    });
}

#[test]
fn export_uses_snapshot_even_when_checkpoint_is_not_busy() {
    with_temp_data_dir(|temp_dir| {
        {
            let mut guard = DATABASE.lock().expect("db lock");
            *guard = None;
        }
        init_database().expect("init");
        {
            let guard = get_db().expect("db");
            let conn = guard.as_ref().expect("connection");
            conn.execute(
                "INSERT INTO sessions (id, title, created_at, updated_at) VALUES ('snap-row', 't', 1, 1)",
                [],
            )
            .expect("insert");
            let busy: i64 = conn
                .query_row("PRAGMA wal_checkpoint(FULL)", [], |row| row.get(0))
                .expect("checkpoint");
            assert_eq!(busy, 0, "checkpoint must not be busy for this test");
        }

        let dest = temp_dir.join("export.sqlite");
        fs::write(&dest, b"previous-export").expect("write existing export");
        let old_link = temp_dir.join("old-link.sqlite");
        fs::hard_link(&dest, &old_link).expect("hard link existing export");

        export_database_backup_file(&dest, None).expect("export");

        // fs::copy overwrites the existing inode in place and clobbers old_link;
        // vacuum_snapshot writes a new file and renames it into place.
        assert_eq!(
            fs::read(&old_link).expect("read old link"),
            b"previous-export"
        );
        let exported: i64 = Connection::open(&dest)
            .expect("open export")
            .query_row(
                "SELECT COUNT(*) FROM sessions WHERE id = 'snap-row'",
                [],
                |row| row.get(0),
            )
            .expect("exported row");
        assert_eq!(exported, 1);
        assert!(!path_with_suffix(&dest, ".partial").exists());
    });
}

#[cfg(unix)]
#[test]
fn vacuum_snapshot_skips_pre_delete_and_cleans_partial_on_rename_error() {
    with_temp_data_dir(|temp_dir| {
        {
            let mut guard = DATABASE.lock().expect("db lock");
            *guard = None;
        }
        init_database().expect("init");

        let dest = temp_dir.join("existing-dir.sqlite");
        fs::create_dir(&dest).expect("create blocking dir");
        let keep = dest.join("keep.txt");
        fs::write(&keep, b"keep").expect("write keep marker");

        let err = export_database_backup_file(&dest, None)
            .expect_err("renaming a file over a directory must fail")
            .to_string();
        assert!(
            err.contains("Failed to finish export at"),
            "expected rename error rather than pre-delete error: {err}"
        );
        assert!(keep.exists(), "existing destination must stay intact");
        assert!(
            !path_with_suffix(&dest, ".partial").exists(),
            "partial snapshot must be removed when rename fails"
        );
    });
}

#[test]
fn resolve_app_data_dir_ignores_empty_override() {
    let base = PathBuf::from("/example/local");
    assert_eq!(
        resolve_app_data_dir(Some(""), Some(base.clone())),
        base.join("pipi-shrimp-agent")
    );
    assert_eq!(
        resolve_app_data_dir(None, Some(base.clone())),
        base.join("pipi-shrimp-agent")
    );
    assert_eq!(
        resolve_app_data_dir(Some("/custom/data"), Some(base)),
        PathBuf::from("/custom/data")
    );
}
