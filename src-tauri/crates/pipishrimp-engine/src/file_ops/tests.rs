use super::*;
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

fn create_temp_root(label: &str) -> PathBuf {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock should be monotonic enough for tests")
        .as_nanos();
    let root = std::env::temp_dir().join(format!("pipi-shrimp-file-test-{}-{}", label, unique));
    fs::create_dir_all(&root).expect("temp root should be created");
    root
}

#[test]
fn write_file_round_trip_reads_same_content() {
    let root = create_temp_root("round-trip");
    let root_string = root.to_string_lossy().to_string();
    let relative_path = "nested/output/result.txt";
    let expected = "alpha\nbeta\ngamma\n";

    let write_result = write_file_for_tool(relative_path, expected, Some(root_string.as_str()))
        .expect("write_file_for_tool should succeed");
    let read_result = read_file_for_tool(relative_path, Some(root_string.as_str()))
        .expect("read_file_for_tool should succeed");

    assert!(write_result.contains("Successfully wrote"));
    assert_eq!(read_result.content, expected);

    fs::remove_dir_all(root).expect("temp root should be removed");
}

#[cfg(unix)]
#[test]
fn write_file_returns_structured_error_for_permission_denied() {
    let root = create_temp_root("permission-denied");
    let root_string = root.to_string_lossy().to_string();
    let read_only_dir = root.join("readonly");
    fs::create_dir_all(&read_only_dir).expect("read-only dir should be created");

    let mut permissions = fs::metadata(&read_only_dir)
        .expect("metadata should exist")
        .permissions();
    permissions.set_mode(0o555);
    fs::set_permissions(&read_only_dir, permissions).expect("permissions should be set");

    let error = write_file_for_tool(
        "readonly/blocked.txt",
        "blocked",
        Some(root_string.as_str()),
    )
    .expect_err("write_file_for_tool should fail in read-only dir");

    assert_eq!(error.error_kind, "access_denied");
    assert_eq!(error.path, "readonly/blocked.txt");
    assert!(error.message.contains("readonly/blocked.txt"));
    assert!(error.cause.to_lowercase().contains("permission denied"));

    let mut cleanup_permissions = fs::metadata(&read_only_dir)
        .expect("metadata should still exist")
        .permissions();
    cleanup_permissions.set_mode(0o755);
    fs::set_permissions(&read_only_dir, cleanup_permissions)
        .expect("permissions should be restorable");
    fs::remove_dir_all(root).expect("temp root should be removed");
}

#[test]
fn write_file_rejects_paths_outside_bound_work_dir() {
    let root = create_temp_root("workdir-scope");
    let outside = create_temp_root("outside-scope");
    let root_string = root.to_string_lossy().to_string();
    let outside_target = outside.join("stolen.txt");

    let error = write_file_for_tool(
        outside_target.to_string_lossy().as_ref(),
        "blocked",
        Some(root_string.as_str()),
    )
    .expect_err("write_file_for_tool should reject writes outside work_dir");

    assert_eq!(error.error_kind, "access_denied");
    assert!(error.cause.contains("outside the bound work directory"));
    assert!(error
        .cause
        .contains("start the session in a folder that contains both"));

    fs::remove_dir_all(root).expect("temp root should be removed");
    fs::remove_dir_all(outside).expect("outside temp root should be removed");
}

#[test]
#[cfg(target_os = "windows")]
fn read_file_resolves_wsl_mnt_work_dir_on_windows() {
    use crate::tools::shell_profile::convert_windows_path_to_wsl;

    let root = create_temp_root("wsl-workdir");
    let root_string = root.to_string_lossy().to_string();
    let wsl_work_dir =
        convert_windows_path_to_wsl(&root_string).expect("temp dir should convert to a /mnt/ path");
    let relative_path = "wsl-roundtrip.txt";
    let expected = "wsl path roundtrip\n";

    write_file_for_tool(relative_path, expected, Some(wsl_work_dir.as_str()))
        .expect("write_file_for_tool should accept a /mnt/ work_dir on Windows");
    let read_result = read_file_for_tool(relative_path, Some(wsl_work_dir.as_str()))
        .expect("read_file_for_tool should read via a /mnt/ work_dir on Windows");

    assert_eq!(read_result.content, expected);

    fs::remove_dir_all(root).expect("temp root should be removed");
}

fn numbered(n: usize) -> String {
    (1..=n).map(|i| format!("line {i}\n")).collect()
}

#[test]
fn slice_returns_a_file_that_fits_unchanged() {
    let text = numbered(10);
    assert_eq!(slice_for_read(&text, None, None, 30_000), text);
    assert_eq!(slice_for_read(&text, None, None, 0), text);
}

#[test]
fn slice_cuts_a_long_file_at_a_line_and_says_how_to_continue() {
    let text = numbered(1000);
    let out = slice_for_read(&text, None, None, 100);
    assert!(out.starts_with("line 1\n"));
    assert!(out.contains("[showing lines 1-"));
    assert!(out.contains("of 1000; call read_file again with offset="));
    assert!(out.chars().count() < 200);
}

#[test]
fn slice_honours_offset_and_limit() {
    let text = numbered(100);
    let out = slice_for_read(&text, Some(10), Some(3), 30_000);
    assert_eq!(out, "line 10\nline 11\nline 12\n[showing lines 10-12 of 100; call read_file again with offset=13 to continue]");
    let tail = slice_for_read(&text, Some(98), Some(50), 30_000);
    assert!(tail.ends_with("[showing lines 98-100 of 100]"));
}

#[test]
fn slice_past_the_end_and_one_huge_line() {
    assert!(slice_for_read(&numbered(3), Some(9), None, 100).contains("past the end"));
    let long = "x".repeat(500);
    let out = slice_for_read(&long, None, None, 100);
    assert!(out.starts_with(&"x".repeat(100)) && !out.contains(&"x".repeat(101)));
    // ... and says the line was cut, even when it is the whole file.
    assert!(
        out.contains("line 1 has 500 characters; only the first 100 are shown"),
        "{out}"
    );
}

#[cfg(unix)]
#[test]
fn a_dangling_link_out_of_the_folder_cannot_be_written_through() {
    let d = std::env::temp_dir().join(format!("pipi-dangling-{}", uuid::Uuid::new_v4()));
    let work = d.join("work");
    let outside = d.join("outside");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(outside.join("new.txt"), work.join("notes.txt")).unwrap();
    let w = work.to_str();
    assert!(write_file_for_tool("notes.txt", "x", w).is_err());
    assert!(!outside.join("new.txt").exists());
    // A link to a missing file inside the folder is fine.
    std::os::unix::fs::symlink(work.join("later.txt"), work.join("alias.txt")).unwrap();
    assert!(write_file_for_tool("alias.txt", "ok", w).is_ok());
    assert_eq!(
        std::fs::read_to_string(work.join("later.txt")).unwrap(),
        "ok"
    );
    // A chain of dangling links ends outside too: every hop is followed.
    std::os::unix::fs::symlink(outside.join("chain.txt"), work.join("hop2")).unwrap();
    std::os::unix::fs::symlink(work.join("hop2"), work.join("hop1")).unwrap();
    assert!(write_file_for_tool("hop1", "x", w).is_err());
    assert!(!outside.join("chain.txt").exists());
    // A full-width line is not a cut one (the newline is not part of it).
    let line = format!("{}\n", "x".repeat(100));
    assert!(!slice_for_read(&line, None, Some(1), 100).contains("only the first"));
    let _ = std::fs::remove_dir_all(&d);
}

fn temp_entries(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .expect("dir should be readable")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(".pipi-tmp-"))
        .collect()
}

#[test]
fn expand_home_only_expands_bare_tilde_or_slash_prefix() {
    assert_eq!(expand_home("~foo.txt"), PathBuf::from("~foo.txt"));
    assert_eq!(expand_home("~backup"), PathBuf::from("~backup"));
    assert_eq!(expand_home("~1"), PathBuf::from("~1"));
    assert_eq!(
        expand_home("~user/file.txt"),
        PathBuf::from("~user/file.txt")
    );

    if let Some(home) = dirs::home_dir() {
        assert_eq!(expand_home("~"), home);
        assert_eq!(
            expand_home("~/sub/file.txt"),
            PathBuf::from(format!("{}/sub/file.txt", home.to_string_lossy()))
        );
        assert_eq!(
            expand_home("~\\sub"),
            PathBuf::from(format!("{}\\sub", home.to_string_lossy()))
        );
    }

    let root = create_temp_root("tilde-relative");
    let root_str = root.to_string_lossy().to_string();
    write_file_for_tool("~foo.txt", "literal", Some(root_str.as_str()))
        .expect("relative ~foo.txt should stay inside work_dir");
    let read = read_file_for_tool("~foo.txt", Some(root_str.as_str()))
        .expect("relative ~foo.txt should be readable");
    assert_eq!(read.content, "literal");
    assert_eq!(
        fs::read_to_string(root.join("~foo.txt")).unwrap(),
        "literal"
    );
    let _ = fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn write_file_replaces_atomically_preserves_mode_and_keeps_new_file_umask() {
    use std::os::unix::fs::MetadataExt;

    let root = create_temp_root("atomic-overwrite");
    let root_str = root.to_string_lossy().to_string();
    let target = root.join("secret.txt");
    fs::write(&target, "old").unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
    let old_ino = fs::metadata(&target).unwrap().ino();

    write_file_for_tool("secret.txt", "new", Some(root_str.as_str())).unwrap();

    let new_meta = fs::metadata(&target).unwrap();
    assert_eq!(fs::read_to_string(&target).unwrap(), "new");
    assert_ne!(
        new_meta.ino(),
        old_ino,
        "overwrite should replace via rename"
    );
    assert_eq!(new_meta.permissions().mode() & 0o777, 0o600);
    assert!(temp_entries(&root).is_empty());

    let ref_file = root.join("ref.txt");
    fs::write(&ref_file, "ref").unwrap();
    write_file_for_tool("fresh.txt", "fresh", Some(root_str.as_str())).unwrap();
    let ref_mode = fs::metadata(&ref_file).unwrap().permissions().mode() & 0o777;
    let fresh_mode = fs::metadata(root.join("fresh.txt"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(fresh_mode, ref_mode);

    let _ = fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn write_file_atomic_handles_symlinks_dangling_hardlinks_fifo_and_readonly_dir() {
    use std::io::Read;
    use std::os::unix::fs::{symlink, FileTypeExt, MetadataExt, OpenOptionsExt};

    struct CleanupDir(PathBuf);
    impl Drop for CleanupDir {
        fn drop(&mut self) {
            let ro = self.0.join("ro");
            if let Ok(meta) = fs::metadata(&ro) {
                let mut perms = meta.permissions();
                perms.set_mode(0o755);
                let _ = fs::set_permissions(&ro, perms);
            }
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    let dir = CleanupDir(create_temp_root("atomic-special"));
    let root = &dir.0;

    // Symlink to regular file: keep the link and atomically replace its target.
    let real = root.join("real.txt");
    let link = root.join("link.txt");
    fs::write(&real, "before").unwrap();
    symlink(&real, &link).unwrap();
    let old_real_ino = fs::metadata(&real).unwrap().ino();
    write_file_atomic(&link, b"after").unwrap();
    assert!(fs::symlink_metadata(&link)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(fs::read_to_string(&real).unwrap(), "after");
    assert_ne!(fs::metadata(&real).unwrap().ino(), old_real_ino);

    // Dangling symlink: write through it without replacing the link.
    let missing = root.join("missing.txt");
    let dangling = root.join("dangling.txt");
    symlink(&missing, &dangling).unwrap();
    write_file_atomic(&dangling, b"created").unwrap();
    assert!(fs::symlink_metadata(&dangling)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(fs::read_to_string(&missing).unwrap(), "created");

    // Multiple hard links: write in place so sibling names keep seeing updates.
    let hl1 = root.join("hl1.txt");
    let hl2 = root.join("hl2.txt");
    fs::write(&hl1, "v1").unwrap();
    fs::hard_link(&hl1, &hl2).unwrap();
    let hl_ino = fs::metadata(&hl1).unwrap().ino();
    write_file_atomic(&hl1, b"v2").unwrap();
    assert_eq!(fs::read_to_string(&hl1).unwrap(), "v2");
    assert_eq!(fs::read_to_string(&hl2).unwrap(), "v2");
    assert_eq!(fs::metadata(&hl1).unwrap().ino(), hl_ino);
    assert_eq!(fs::metadata(&hl2).unwrap().ino(), hl_ino);

    // FIFO (non-regular file): write in place without replacing the FIFO.
    let fifo = root.join("pipe");
    let c_fifo = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
    let mut reader = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&fifo)
        .unwrap();
    write_file_atomic(&fifo, b"via-fifo").unwrap();
    assert!(fs::symlink_metadata(&fifo).unwrap().file_type().is_fifo());
    let mut buf = Vec::new();
    reader.read_to_end(&mut buf).unwrap();
    assert_eq!(buf, b"via-fifo");

    // Read-only directory with writable file: fall back to writing in place.
    let ro = root.join("ro");
    fs::create_dir_all(&ro).unwrap();
    let ro_file = ro.join("writable.txt");
    fs::write(&ro_file, "old").unwrap();
    fs::set_permissions(&ro_file, fs::Permissions::from_mode(0o644)).unwrap();
    let ro_ino = fs::metadata(&ro_file).unwrap().ino();
    fs::set_permissions(&ro, fs::Permissions::from_mode(0o555)).unwrap();
    write_file_atomic(&ro_file, b"in-place").unwrap();
    assert_eq!(fs::read_to_string(&ro_file).unwrap(), "in-place");
    assert_eq!(fs::metadata(&ro_file).unwrap().ino(), ro_ino);
    assert!(temp_entries(&ro).is_empty());

    assert!(temp_entries(root).is_empty());
}

#[test]
fn write_file_atomic_leaves_no_temp_file_on_error() {
    let root = create_temp_root("atomic-error");
    let missing_parent = root.join("no-such-dir").join("file.txt");
    assert!(write_file_atomic(&missing_parent, b"x").is_err());

    let subdir = root.join("subdir");
    fs::create_dir_all(&subdir).unwrap();
    assert!(write_file_atomic(&subdir, b"x").is_err());

    assert!(temp_entries(&root).is_empty());
    assert!(temp_entries(&subdir).is_empty());
    let _ = fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn write_file_does_not_replace_a_read_only_file() {
    let root = create_temp_root("read-only");
    let root_str = root.to_string_lossy().to_string();
    let target = root.join("locked.txt");
    fs::write(&target, "keep").unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o444)).unwrap();
    assert!(write_file_for_tool("locked.txt", "new", Some(root_str.as_str())).is_err());
    assert_eq!(fs::read_to_string(&target).unwrap(), "keep");
    let _ = fs::remove_dir_all(&root);
}
