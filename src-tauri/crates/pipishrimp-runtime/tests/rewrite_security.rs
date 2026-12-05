//! `pathRewrites` + the real engine tools: rewriting happens first and the
//! engine's `path_security` then judges the REWRITTEN path, so `..` and
//! symlinks cannot be used to leave the work dir.

use pipishrimp_core::mock::{MemoryStore, MockLlm, MockStep};
use pipishrimp_core::{PolicyGate, RuntimeConfig, RuntimeDeps, SessionRuntime, TurnOptions};
use pipishrimp_protocol::{Event, PathRewrite, PermissionMode, SessionCreateParams};
use pipishrimp_runtime::EngineToolExecutor;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

/// Runs one scripted tool call and returns (content, is_error) of its result.
async fn run_call(
    work_dir: &std::path::Path,
    tool: &str,
    args: Value,
    rewrites: Vec<PathRewrite>,
) -> (String, bool) {
    let rt = SessionRuntime::new(
        RuntimeDeps {
            llm: Arc::new(MockLlm::new(vec![
                MockStep::tool("c1", tool, &args.to_string()),
                MockStep::text("done"),
            ])),
            tools: Arc::new(EngineToolExecutor::new().with_default_work_dir(None)),
            store: Arc::new(MemoryStore::new()),
            permissions: Arc::new(PolicyGate),
        },
        RuntimeConfig::default(),
    );
    let mut rx = rt.subscribe();
    let meta = rt
        .create_session(SessionCreateParams {
            title: None,
            project_folder: Some(work_dir.to_string_lossy().into_owned()),
            model: None,
        })
        .await
        .unwrap();
    rt.send_turn(
        &meta.id,
        "go",
        TurnOptions {
            permission_mode: Some(PermissionMode::AllowAll),
            path_rewrites: rewrites,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let mut result = None;
    loop {
        let env = tokio::time::timeout(Duration::from_secs(20), rx.recv())
            .await
            .expect("timeout")
            .unwrap();
        match env.event {
            Event::ToolResult {
                content, is_error, ..
            } => result = Some((content, is_error)),
            Event::TurnComplete { .. } | Event::Error { .. } => break,
            _ => {}
        }
    }
    result.expect("tool result")
}

fn rule(from: &std::path::Path, to: &std::path::Path) -> Vec<PathRewrite> {
    vec![PathRewrite {
        from: from.to_string_lossy().into_owned(),
        to: to.to_string_lossy().into_owned(),
        except: vec![],
    }]
}

#[tokio::test]
async fn rewritten_path_is_used_for_a_normal_write() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let (exp, code) = (root.join("exp"), root.join("iter").join("code"));
    std::fs::create_dir_all(&exp).unwrap();
    std::fs::create_dir_all(&code).unwrap();
    let (content, is_error) = run_call(
        &root.join("iter"),
        "write_file",
        json!({"path": exp.join("a.txt"), "content": "hello"}),
        rule(&exp, &code),
    )
    .await;
    assert!(!is_error, "{content}");
    assert_eq!(
        std::fs::read_to_string(code.join("a.txt")).unwrap(),
        "hello"
    );
    assert!(
        !exp.join("a.txt").exists(),
        "the original dir must stay untouched"
    );
}

#[tokio::test]
async fn dotdot_through_the_rewritten_prefix_cannot_escape() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let (exp, code) = (root.join("exp"), root.join("iter").join("code"));
    std::fs::create_dir_all(&exp).unwrap();
    std::fs::create_dir_all(&code).unwrap();
    let secret = root.join("secret.txt");
    std::fs::write(&secret, "TOPSECRET").unwrap();
    let work = root.join("iter");
    // Both spellings reach `secret.txt` outside the work dir after rewriting.
    for p in [
        format!("{}/../../../secret.txt", exp.display()),
        format!("{}/sub/../../../../secret.txt", exp.display()),
    ] {
        let (content, is_error) =
            run_call(&work, "read_file", json!({"path": p}), rule(&exp, &code)).await;
        assert!(!content.contains("TOPSECRET"), "{p}: {content}");
        assert!(
            is_error,
            "{p}: expected a path_security error, got {content}"
        );
    }
    // A write through `..` must not create a file outside the work dir either.
    let target = root.join("planted.txt");
    let (_c, _e) = run_call(
        &work,
        "write_file",
        json!({"path": format!("{}/../../../planted.txt", exp.display()), "content": "x"}),
        rule(&exp, &code),
    )
    .await;
    assert!(!target.exists(), "write escaped the work dir");
}

#[cfg(unix)]
#[tokio::test]
async fn symlink_inside_the_rewrite_target_cannot_escape() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let (exp, code) = (root.join("exp"), root.join("iter").join("code"));
    std::fs::create_dir_all(&exp).unwrap();
    std::fs::create_dir_all(&code).unwrap();
    let outside = root.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("secret.txt"), "TOPSECRET").unwrap();
    std::os::unix::fs::symlink(&outside, code.join("link")).unwrap();
    let work = root.join("iter");

    let (content, is_error) = run_call(
        &work,
        "read_file",
        json!({"path": exp.join("link").join("secret.txt")}),
        rule(&exp, &code),
    )
    .await;
    assert!(!content.contains("TOPSECRET"), "symlink escaped: {content}");
    assert!(is_error, "expected a path_security error, got {content}");

    let (_c, _e) = run_call(
        &work,
        "write_file",
        json!({"path": exp.join("link").join("planted.txt"), "content": "x"}),
        rule(&exp, &code),
    )
    .await;
    assert!(
        !outside.join("planted.txt").exists(),
        "symlink write escaped"
    );
}
