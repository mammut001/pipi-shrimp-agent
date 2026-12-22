use super::*;
use serde_json::json;
use std::path::{Path, PathBuf};

fn tmp(label: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("pipi-edit-{label}-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&d).unwrap();
    d.canonicalize().unwrap()
}

fn e(o: &str, n: &str) -> Edit {
    Edit {
        old_text: o.into(),
        new_text: n.into(),
    }
}

fn run(dir: &Path, file: &str, edits: &[Edit]) -> Result<String, String> {
    edit_file_for_tool(file, edits, Some(dir.to_str().unwrap()))
}

#[test]
fn single_edit_and_diff() {
    let d = tmp("single");
    fs::write(d.join("a.txt"), "one\ntwo\nthree\nfour\n").unwrap();
    let out = run(&d, "a.txt", &[e("two", "TWO")]).unwrap();
    assert_eq!(
        fs::read_to_string(d.join("a.txt")).unwrap(),
        "one\nTWO\nthree\nfour\n"
    );
    assert!(out.contains("Applied 1 edit to"));
    assert!(out.contains("@@ -1,4 +1,4 @@"), "{out}");
    assert!(out.contains("-two\n+TWO\n"), "{out}");
    assert!(out.contains(" one\n"));
}

#[test]
fn multi_edit_matches_original_not_incremental() {
    let d = tmp("multi");
    fs::write(d.join("a.txt"), "a\nb\nc\n").unwrap();
    // Edit 1's new_text contains "b"-like text; matching is on the original only.
    run(&d, "a.txt", &[e("a", "b"), e("c", "a")]).unwrap();
    assert_eq!(fs::read_to_string(d.join("a.txt")).unwrap(), "b\nb\na\n");
}

#[test]
fn zero_matches_names_the_edit_and_changes_nothing() {
    let d = tmp("zero");
    fs::write(d.join("a.txt"), "x\ny\n").unwrap();
    let err = run(&d, "a.txt", &[e("x", "X"), e("nope", "Z")]).unwrap_err();
    assert!(err.contains("edit 2") && err.contains("0 times"), "{err}");
    assert_eq!(fs::read_to_string(d.join("a.txt")).unwrap(), "x\ny\n");
}

#[test]
fn many_matches_report_lines() {
    let d = tmp("many");
    fs::write(d.join("a.txt"), "foo\nbar\nfoo\nbaz\nfoo\n").unwrap();
    let err = run(&d, "a.txt", &[e("foo", "x")]).unwrap_err();
    assert!(
        err.contains("edit 1") && err.contains("3 times") && err.contains("lines 1, 3, 5"),
        "{err}"
    );
    assert_eq!(
        fs::read_to_string(d.join("a.txt")).unwrap(),
        "foo\nbar\nfoo\nbaz\nfoo\n"
    );
}

#[test]
fn self_overlapping_pattern_is_ambiguous() {
    let d = tmp("selfoverlap");
    fs::write(d.join("a.txt"), "aaa").unwrap();
    let err = run(&d, "a.txt", &[e("aa", "b")]).unwrap_err();
    assert!(err.contains("2 times"), "{err}");
}

#[test]
fn overlapping_edits_rejected() {
    let d = tmp("overlap");
    fs::write(d.join("a.txt"), "hello world\n").unwrap();
    let err = run(&d, "a.txt", &[e("hello wor", "x"), e("o world", "y")]).unwrap_err();
    assert!(err.contains("overlap"), "{err}");
    assert_eq!(
        fs::read_to_string(d.join("a.txt")).unwrap(),
        "hello world\n"
    );
}

#[test]
fn same_line_edits_ok() {
    let d = tmp("sameline");
    fs::write(d.join("a.txt"), "let a = 1; let b = 2;\n").unwrap();
    let out = run(&d, "a.txt", &[e("a = 1", "a = 10"), e("b = 2", "b = 20")]).unwrap();
    assert_eq!(
        fs::read_to_string(d.join("a.txt")).unwrap(),
        "let a = 10; let b = 20;\n"
    );
    assert!(out.contains("+let a = 10; let b = 20;"), "{out}");
}

#[test]
fn crlf_preserved() {
    let d = tmp("crlf");
    fs::write(d.join("a.txt"), "a\r\nb\r\nc\r\n").unwrap();
    run(&d, "a.txt", &[e("a\nb", "A\nB\nB2")]).unwrap();
    assert_eq!(
        fs::read_to_string(d.join("a.txt")).unwrap(),
        "A\r\nB\r\nB2\r\nc\r\n"
    );
}

#[test]
fn no_trailing_newline_preserved() {
    let d = tmp("nonl");
    fs::write(d.join("a.txt"), "a\nb").unwrap();
    run(&d, "a.txt", &[e("b", "c")]).unwrap();
    assert_eq!(fs::read_to_string(d.join("a.txt")).unwrap(), "a\nc");
}

#[test]
fn deletion_and_empty_old_text() {
    let d = tmp("del");
    fs::write(d.join("a.txt"), "a\nb\nc\n").unwrap();
    let out = run(&d, "a.txt", &[e("b\n", "")]).unwrap();
    assert_eq!(fs::read_to_string(d.join("a.txt")).unwrap(), "a\nc\n");
    assert!(out.contains("-b\n"), "{out}");
    let err = run(&d, "a.txt", &[e("", "x")]).unwrap_err();
    assert!(err.contains("old_text is empty"), "{err}");
}

#[test]
fn binary_and_oversize_refused() {
    let d = tmp("bin");
    fs::write(d.join("b.bin"), b"ab\0cd").unwrap();
    assert!(run(&d, "b.bin", &[e("ab", "x")])
        .unwrap_err()
        .contains("binary"));
    fs::write(d.join("bad.txt"), [0xff, 0xfe, b'a']).unwrap();
    assert!(run(&d, "bad.txt", &[e("a", "x")])
        .unwrap_err()
        .contains("UTF-8"));
    fs::write(
        d.join("big.txt"),
        vec![b'a'; (MAX_EDIT_FILE_BYTES + 1) as usize],
    )
    .unwrap();
    assert!(run(&d, "big.txt", &[e("a", "x")])
        .unwrap_err()
        .contains("limit"));
}

#[test]
fn missing_file_and_dir_refused() {
    let d = tmp("missing");
    assert!(run(&d, "nope.txt", &[e("a", "b")]).is_err());
    fs::create_dir_all(d.join("sub")).unwrap();
    assert!(run(&d, "sub", &[e("a", "b")])
        .unwrap_err()
        .contains("regular file"));
}

#[test]
fn path_escape_refused() {
    let d = tmp("escape");
    let outside = tmp("outside");
    fs::write(outside.join("secret.txt"), "secret\n").unwrap();
    let work = d.join("work");
    fs::create_dir_all(&work).unwrap();
    let rel = format!(
        "../../{}/secret.txt",
        outside.file_name().unwrap().to_string_lossy()
    );
    assert!(run(&work, &rel, &[e("secret", "x")])
        .unwrap_err()
        .contains("outside"));
    let abs = outside.join("secret.txt");
    assert!(run(&work, abs.to_str().unwrap(), &[e("secret", "x")]).is_err());
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(outside.join("secret.txt"), work.join("link.txt")).unwrap();
        assert!(run(&work, "link.txt", &[e("secret", "x")])
            .unwrap_err()
            .contains("outside"));
        std::os::unix::fs::symlink(&outside, work.join("linkdir")).unwrap();
        assert!(run(&work, "linkdir/secret.txt", &[e("secret", "x")])
            .unwrap_err()
            .contains("outside"));
    }
    assert_eq!(
        fs::read_to_string(outside.join("secret.txt")).unwrap(),
        "secret\n"
    );
}

#[test]
fn parse_shapes() {
    let a = parse_edits(&json!({"path":"p","edits":[{"old_text":"a","new_text":""}]})).unwrap();
    assert_eq!(a, vec![e("a", "")]);
    let b = parse_edits(&json!({"path":"p","old_text":"a","new_text":"b"})).unwrap();
    assert_eq!(b, vec![e("a", "b")]);
    assert!(parse_edits(&json!({"path":"p"})).is_err());
    // The list sent as a (cut-off) string: the error names the flat form.
    let e = parse_edits(&json!({"path":"p","edits":"[{\"old_text\">fn main"})).unwrap_err();
    assert!(e.contains("top-level parameters"), "{e}");
    assert!(parse_edits(&json!({"path":"p","edits":[]})).is_err());
    assert!(parse_edits(&json!({"path":"p","old_text":"a"})).is_err());
    assert!(parse_edits(
        &json!({"path":"p","edits":[{"old_text":"a","new_text":"b"}],"old_text":"a","new_text":"b"})
    )
    .is_err());
}

#[test]
fn diff_shows_only_the_lines_that_changed() {
    let file = "a\nb\nc\nd\ne\n";
    let edits = [Edit {
        old_text: "b\nc\nd\n".into(),
        new_text: "b\nC\nd\nx\n".into(),
    }];
    let d = render_diff(file, &edits, "f");
    let body: Vec<&str> = d.lines().skip(3).collect();
    assert_eq!(body, [" a", " b", "-c", "+C", " d", "+x", " e"], "{d}");
    assert!(d.contains("@@ -1,5 +1,6 @@"), "{d}");
    // A changed middle among unchanged lines (the LCS keeps the shared ones as context).
    let edits = [Edit {
        old_text: "a\nb\nc\nd\ne".into(),
        new_text: "a\nB\nc\nD\ne".into(),
    }];
    let body: Vec<String> = render_diff(file, &edits, "f")
        .lines()
        .skip(3)
        .map(String::from)
        .collect();
    assert_eq!(body, [" a", "-b", "+B", " c", "-d", "+D", " e"]);
}

#[test]
fn diff_is_capped() {
    let d = tmp("cap");
    let body: String = (0..400).map(|i| format!("line{i}\n")).collect();
    fs::write(d.join("a.txt"), &body).unwrap();
    let edits: Vec<Edit> = (0..400)
        .step_by(10)
        .map(|i| e(&format!("line{i}\n"), &format!("LINE{i}\n")))
        .collect();
    let out = run(&d, "a.txt", &edits).unwrap();
    assert!(out.contains("diff truncated"));
    assert!(out.lines().count() < 120);
}

#[tokio::test]
async fn registry_executes_and_validates_schema() {
    use crate::tools::registry::{register_builtin_tools, ToolRegistry};
    let d = tmp("registry");
    fs::write(d.join("a.txt"), "hi there\n").unwrap();
    let mut reg = ToolRegistry::new();
    register_builtin_tools(&mut reg);
    assert!(!reg.is_read_only("edit_file"));
    let req = crate::tools::ToolCallRequest {
        id: "1".into(),
        name: "edit_file".into(),
        arguments: json!({"path":"a.txt","old_text":"hi","new_text":"bye"}).to_string(),
        work_dir: Some(d.to_string_lossy().into_owned()),
        source: crate::tools::ToolExecutionSource::AssistantToolCall,
        allowed_tools: None,
        api_key: None,
        model: None,
        base_url: None,
        provider: None,
        api_format: None,
        provider_capabilities: None,
        approval_token: None,
        execution_mode: None,
    };
    let r = reg.execute_with_context(&req, None).await.unwrap();
    assert!(!r.is_error, "{}", r.content);
    assert_eq!(fs::read_to_string(d.join("a.txt")).unwrap(), "bye there\n");
}

#[test]
fn a_miss_points_at_the_text_the_model_meant() {
    let file =
        "fn main() {\n    let total = items.iter().sum::<u32>();\n    println!(\"{total}\");\n}\n";
    // wrong indentation
    let e = apply_edits(
        file,
        &[Edit {
            old_text: "\tlet total = items.iter().sum::<u32>();".into(),
            new_text: "x".into(),
        }],
    )
    .unwrap_err();
    assert!(e.contains("line 2 differs only in whitespace"), "{e}");
    assert!(
        e.contains("    2|     let total = items.iter().sum::<u32>();"),
        "{e}"
    );
    // a small typo
    let e = apply_edits(
        file,
        &[Edit {
            old_text: "let totl = items.iter().sum::<u32>();".into(),
            new_text: "x".into(),
        }],
    )
    .unwrap_err();
    assert!(e.contains("line 2 is the closest"), "{e}");
    // nothing close: no hint
    let e = apply_edits(
        file,
        &[Edit {
            old_text: "completely unrelated text here".into(),
            new_text: "x".into(),
        }],
    )
    .unwrap_err();
    assert!(!e.contains("closest"), "{e}");
}

fn temp_entries(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(".pipi-tmp-"))
        .collect()
}

#[test]
fn long_filename_near_limit_edits_cleanly() {
    let d = tmp("longname");
    let name = format!("{}.txt", "a".repeat(246));
    let path = d.join(&name);
    fs::write(&path, "old\n").unwrap();
    run(&d, &name, &[e("old", "new")]).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "new\n");
    assert!(temp_entries(&d).is_empty());
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn concurrent_atomic_writes_do_not_collide_or_leak_temp_files() {
    use std::sync::{Arc, Barrier};
    use std::thread;

    let d = tmp("concurrent");
    let path = Arc::new(d.join("shared.txt"));
    fs::write(&*path, "initial\n").unwrap();

    let threads = 8;
    let barrier = Arc::new(Barrier::new(threads));
    let expected: Vec<String> = (0..threads)
        .map(|i| format!("thread-{i:02}\n").repeat(64))
        .collect();

    let handles: Vec<_> = (0..threads)
        .map(|i| {
            let path = Arc::clone(&path);
            let barrier = Arc::clone(&barrier);
            let payload = expected[i].clone();
            thread::spawn(move || {
                barrier.wait();
                for _ in 0..5 {
                    write_file_atomic(&path, payload.as_bytes()).unwrap();
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }

    let final_content = fs::read_to_string(&*path).unwrap();
    assert!(expected.contains(&final_content), "torn write detected");
    assert!(temp_entries(&d).is_empty());
    let _ = fs::remove_dir_all(&d);
}

#[cfg(unix)]
#[test]
fn preserves_private_mode_on_edit() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let d = tmp("perms");
    let path = d.join("secret.txt");
    fs::write(&path, "token=old\n").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let old_ino = fs::metadata(&path).unwrap().ino();

    run(&d, "secret.txt", &[e("old", "new")]).unwrap();

    let meta = fs::metadata(&path).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "token=new\n");
    assert_ne!(meta.ino(), old_ino);
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    assert!(temp_entries(&d).is_empty());
    let _ = fs::remove_dir_all(&d);
}

#[cfg(unix)]
#[test]
fn a_read_only_file_is_not_replaced() {
    use std::os::unix::fs::PermissionsExt;

    // SAFETY: geteuid has no preconditions. Root may write anything.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let d = tmp("read-only");
    let path = d.join("locked.txt");
    fs::write(&path, "a = old\n").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();

    let err = run(&d, "locked.txt", &[e("old", "new")]).unwrap_err();

    assert!(
        format!("{err:?}")
            .to_lowercase()
            .contains("permission denied"),
        "{err:?}"
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), "a = old\n");
    assert!(temp_entries(&d).is_empty());
    let _ = fs::remove_dir_all(&d);
}
