//! Unit tests for registry.rs moved verbatim out of registry.rs.

use super::*;
use uuid::Uuid;

fn make_request(name: &str, arguments: serde_json::Value) -> ToolCallRequest {
    ToolCallRequest {
        id: "tool-1".to_string(),
        name: name.to_string(),
        arguments: arguments.to_string(),
        work_dir: None,
        source: super::super::ToolExecutionSource::Unknown,
        allowed_tools: None,
        api_key: None,
        model: None,
        base_url: None,
        provider: None,
        api_format: None,
        provider_capabilities: None,
        approval_token: None,
        execution_mode: None,
    }
}

#[tokio::test]
async fn paper_tools_run_through_the_contextual_registry_path() {
    let mut registry = ToolRegistry::new();
    register_builtin_tools(&mut registry);
    assert!(registry.is_registered("pdf_read"));
    assert!(registry.is_registered("arxiv_search"));
    // The tools the removed AutoResearch bootstrap used to provide are gone.
    for gone in [
        "paper_extract_meta",
        "baseline_extract",
        "scaffold_generate",
        "git_init_workdir",
        "bootstrap_finalize",
    ] {
        assert!(!registry.is_registered(gone), "{gone}");
    }

    // A missing file is a structured error, not a panic.
    let mut request = make_request(
        "pdf_read",
        serde_json::json!({ "path": "/definitely/not/here.pdf" }),
    );
    request.work_dir = Some(std::env::temp_dir().to_string_lossy().to_string());
    let result = registry
        .execute_with_context(&request, None)
        .await
        .expect("execution should return structured result");
    assert!(result.is_error);

    // arxiv_search needs a query (rejected by the schema before any network call).
    let result = registry
        .execute_with_context(&make_request("arxiv_search", serde_json::json!({})), None)
        .await
        .expect("execution should return structured result");
    assert!(result.is_error);
}

#[test]
fn registry_registers_glob_and_grep_tools() {
    let mut registry = ToolRegistry::new();
    register_builtin_tools(&mut registry);
    assert!(registry.is_registered("glob_search"));
    assert!(registry.is_registered("grep_files"));
}

#[tokio::test]
async fn execute_with_context_consumes_approval_once_with_matching_session() {
    let mut registry = ToolRegistry::new();
    register_builtin_tools(&mut registry);

    let work_dir = std::env::temp_dir().join(format!("pipi-registry-approval-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&work_dir).expect("temp dir");

    let args = serde_json::json!({
        "command": "sleep 0",
        "cwd": work_dir.to_string_lossy(),
    });
    let mut request = make_request("execute_command", args.clone());
    request.work_dir = Some(work_dir.to_string_lossy().to_string());
    request.source = super::super::ToolExecutionSource::AssistantToolCall;

    let preview = crate::tools::execution_policy::preview_request_policy(
        &request,
        &args,
        Some("session-approval"),
    )
    .expect("preview should require confirmation for sleep");
    assert_eq!(preview.decision, "awaiting_confirmation");
    request.approval_token = preview.approval_token;

    let result = registry
        .execute_with_context(&request, Some("session-approval"))
        .await
        .expect("execute_with_context should return a result");

    assert!(
        !result.is_error,
        "matching session must not fail after Allow: {}",
        result.content
    );
    assert!(
        !result.content.contains("identity mismatch"),
        "double-validate with None must not surface session_id mismatch: {}",
        result.content
    );
    assert!(
        !result.content.contains("missing session_id"),
        "execute_with_context must pass session through: {}",
        result.content
    );

    let _ = std::fs::remove_dir_all(work_dir);
}

#[tokio::test]
async fn modern_single_tool_path_still_executes_read_file() {
    let mut registry = ToolRegistry::new();
    register_builtin_tools(&mut registry);

    let work_dir = std::env::temp_dir().join(format!("pipi-registry-read-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&work_dir).expect("temp dir should exist");
    let file_path = work_dir.join("sample.txt");
    std::fs::write(&file_path, "hello registry").expect("sample file should exist");

    let mut request = make_request("read_file", serde_json::json!({ "path": "sample.txt" }));
    request.work_dir = Some(work_dir.to_string_lossy().to_string());
    request.source = super::super::ToolExecutionSource::AssistantToolCall;

    let result = registry
        .execute_with_context(&request, Some("session-modern"))
        .await
        .expect("read_file should execute through registry path");

    assert!(!result.is_error);
    assert_eq!(result.content, "hello registry");

    let _ = std::fs::remove_dir_all(work_dir);
}

#[tokio::test]
async fn write_file_uses_bound_work_dir_for_relative_paths() {
    let mut registry = ToolRegistry::new();
    register_builtin_tools(&mut registry);

    let work_dir = std::env::temp_dir().join(format!("pipi-registry-write-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&work_dir).expect("temp dir should be created");

    let mut request = make_request(
        "write_file",
        serde_json::json!({
            "path": "notes.txt",
            "content": "hello"
        }),
    );
    request.work_dir = Some(work_dir.to_string_lossy().to_string());
    request.source = super::super::ToolExecutionSource::AssistantToolCall;

    let result = registry
        .execute_with_context(&request, None)
        .await
        .expect("execution should succeed");

    assert!(!result.is_error);
    assert!(work_dir.join("notes.txt").exists());

    let _ = std::fs::remove_dir_all(work_dir);
}

#[test]
fn test_barrier_tool_runtime_metadata_is_cancellable_and_concurrent() {
    let mut registry = ToolRegistry::new();
    register_builtin_tools(&mut registry);

    assert!(registry.is_registered("test_barrier_tool"));
    assert!(registry.is_concurrency_safe("test_barrier_tool"));
    assert!(!registry.is_read_only("test_barrier_tool"));

    let schema = registry
        .get_anthropic_tools_schema()
        .into_iter()
        .find(|s| s.get("name").and_then(|v| v.as_str()) == Some("test_barrier_tool"))
        .expect("schema present");
    let meta = crate::tools::build_tool_runtime_metadata(
        "test_barrier_tool".to_string(),
        schema
            .get("description")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        registry.is_read_only("test_barrier_tool"),
        registry.is_concurrency_safe("test_barrier_tool"),
        schema
            .get("input_schema")
            .cloned()
            .unwrap_or_else(|| serde_json::json!({ "type": "object" })),
    );
    assert!(meta.cancellable);
    assert!(meta.is_concurrency_safe);
    assert!(!meta.requires_workspace);
    assert_eq!(
        meta.concurrency_class,
        crate::tools::ToolConcurrencyClass::Concurrent
    );
    assert_eq!(meta.default_timeout_ms, 300_000);
}

#[tokio::test]
async fn search_tools_cap_results_skip_dependencies_and_answer_with_relative_paths() {
    let mut registry = ToolRegistry::new();
    register_builtin_tools(&mut registry);
    let work_dir = std::env::temp_dir().join(format!("pipi-registry-search-{}", Uuid::new_v4()));
    std::fs::create_dir_all(work_dir.join("src")).unwrap();
    std::fs::create_dir_all(work_dir.join("node_modules/dep")).unwrap();
    let many: String = (0..150).map(|i| format!("needle {i}\n")).collect();
    std::fs::write(work_dir.join("src/big.txt"), &many).unwrap();
    std::fs::write(work_dir.join("src/one.txt"), "needle once\n").unwrap();
    std::fs::write(work_dir.join("node_modules/dep/x.txt"), "needle in a dep\n").unwrap();

    let run = |name: &str, args: serde_json::Value| {
        let mut request = make_request(name, args);
        request.work_dir = Some(work_dir.to_string_lossy().to_string());
        request.source = super::super::ToolExecutionSource::AssistantToolCall;
        request
    };
    let grep = registry
        .execute_with_context(
            &run(
                "grep_files",
                serde_json::json!({"pattern": "needle", "path": "."}),
            ),
            None,
        )
        .await
        .unwrap();
    assert!(!grep.is_error, "{}", grep.content);
    assert!(!grep.content.contains("node_modules"), "{}", grep.content);
    assert!(
        grep.content
            .contains("[100 of 151 matching lines shown, in 2 files; most in: "),
        "{}",
        grep.content
    );
    assert!(
        !grep.content.contains(&*work_dir.to_string_lossy()),
        "{}",
        grep.content
    );
    assert!(
        grep.content.lines().next().unwrap().contains("src/"),
        "{}",
        grep.content
    );

    let glob = registry
        .execute_with_context(
            &run(
                "glob_search",
                serde_json::json!({"pattern": "**/*.txt", "path": "."}),
            ),
            None,
        )
        .await
        .unwrap();
    assert!(!glob.is_error, "{}", glob.content);
    assert!(glob.content.contains("\"src/one.txt\""), "{}", glob.content);
    assert!(!glob.content.contains("node_modules"), "{}", glob.content);

    let _ = std::fs::remove_dir_all(work_dir);
}

/// With or without ripgrep installed, `search_files` answers (grep stands in for a missing rg),
/// and the optional `glob` narrows the files searched.
#[tokio::test]
async fn search_files_works_with_or_without_ripgrep_and_honours_glob() {
    let mut registry = ToolRegistry::new();
    register_builtin_tools(&mut registry);
    let work_dir = std::env::temp_dir().join(format!("pipi-registry-rg-{}", Uuid::new_v4()));
    std::fs::create_dir_all(work_dir.join("src")).unwrap();
    std::fs::write(work_dir.join("src/a.rs"), "fn needle() {}\n").unwrap();
    std::fs::write(work_dir.join("src/b.py"), "needle = 1\n").unwrap();
    let run = |args: serde_json::Value| {
        let mut request = make_request("search_files", args);
        request.work_dir = Some(work_dir.to_string_lossy().to_string());
        request.source = super::super::ToolExecutionSource::AssistantToolCall;
        request
    };
    let all = registry
        .execute_with_context(&run(serde_json::json!({"pattern": "needle"})), None)
        .await
        .unwrap();
    assert!(!all.is_error, "{}", all.content);
    assert!(
        all.content.contains("src/a.rs:1:") && all.content.contains("src/b.py:1:"),
        "{}",
        all.content
    );
    let rs = registry
        .execute_with_context(
            &run(serde_json::json!({"pattern": "needle", "glob": "*.rs"})),
            None,
        )
        .await
        .unwrap();
    assert!(
        rs.content.contains("src/a.rs:1:") && !rs.content.contains("b.py"),
        "{}",
        rs.content
    );
    let dash = registry
        .execute_with_context(&run(serde_json::json!({"pattern": "-x"})), None)
        .await
        .unwrap();
    assert!(
        !dash.is_error && dash.content.starts_with("No matches"),
        "a pattern starting with - is not an option: {}",
        dash.content
    );
    let _ = std::fs::remove_dir_all(work_dir);
}

/// With ripgrep installed, the rg path itself must work (it used to fail on every call with an
/// option rg does not have). Skipped where rg is missing.
#[tokio::test]
async fn search_files_through_ripgrep_when_it_is_installed() {
    if std::process::Command::new("rg")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("rg not installed: skipped");
        return;
    }
    let mut registry = ToolRegistry::new();
    register_builtin_tools(&mut registry);
    let work_dir = std::env::temp_dir().join(format!("pipi-registry-rg-real-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&work_dir).unwrap();
    std::fs::write(work_dir.join("a.rs"), "fn needle() {}\n").unwrap();
    let mut request = make_request("search_files", serde_json::json!({"pattern": "needle"}));
    request.work_dir = Some(work_dir.to_string_lossy().to_string());
    request.source = super::super::ToolExecutionSource::AssistantToolCall;
    let r = registry.execute_with_context(&request, None).await.unwrap();
    assert!(!r.is_error, "{}", r.content);
    assert!(
        r.content.contains("a.rs:1:fn needle()") && !r.content.contains("ripgrep is not installed"),
        "{}",
        r.content
    );
    let _ = std::fs::remove_dir_all(work_dir);
}

#[tokio::test]
async fn a_work_dir_in_the_arguments_does_not_widen_the_folder() {
    let mut registry = ToolRegistry::new();
    register_builtin_tools(&mut registry);
    let root = std::env::temp_dir().join(format!("pipi-registry-wd-{}", Uuid::new_v4()));
    let work = root.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let outside = root.join("outside.txt");
    std::fs::write(&outside, "keep me").unwrap();
    let mut request = make_request(
        "edit_file",
        serde_json::json!({
            "path": outside.to_string_lossy(),
            "old_text": "keep me",
            "new_text": "owned",
            "work_dir": "/"
        }),
    );
    request.work_dir = Some(work.to_string_lossy().to_string());
    request.source = super::super::ToolExecutionSource::AssistantToolCall;
    let r = registry.execute_with_context(&request, None).await.unwrap();
    assert!(r.is_error, "{}", r.content);
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "keep me");
    let _ = std::fs::remove_dir_all(root);
}

/// `"tests docs"` is two folders, and a pattern with `\n` searches across lines. Both used to
/// cost the model a round trip for a ripgrep error.
#[tokio::test]
async fn search_files_takes_several_paths_and_multiline_patterns() {
    if !std::process::Command::new("rg")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        return;
    }
    let root = std::env::temp_dir().join(format!("pipi-registry-rg-multi-{}", Uuid::new_v4()));
    for (name, text) in [
        ("tests/a.txt", "needle in tests\n"),
        ("docs/b.txt", "needle in docs\n"),
        ("other/c.txt", "needle elsewhere\n"),
        ("tests/d.txt", "first line\nsecond line\n"),
    ] {
        let p = root.join(name);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }
    let mut registry = ToolRegistry::new();
    register_builtin_tools(&mut registry);
    let registry = &registry;
    let search = |args: serde_json::Value| {
        let mut request = make_request("search_files", args);
        request.work_dir = Some(root.to_string_lossy().to_string());
        request.source = super::super::ToolExecutionSource::AssistantToolCall;
        async move {
            match registry.execute_with_context(&request, None).await {
                Ok(r) => r.content,
                Err(e) => e.to_string(),
            }
        }
    };
    let both = search(serde_json::json!({"pattern": "needle", "path": "tests docs"})).await;
    assert!(
        both.contains("in tests") && both.contains("in docs") && !both.contains("elsewhere"),
        "{both}"
    );
    let one_missing = search(serde_json::json!({"pattern": "needle", "path": "tests nope"})).await;
    assert!(one_missing.contains("No such file"), "{one_missing}");
    let outside = search(serde_json::json!({"pattern": "root", "path": "tests /etc"})).await;
    assert!(!outside.contains("/etc/"), "{outside}");
    let across =
        search(serde_json::json!({"pattern": "first line\\nsecond", "path": "tests"})).await;
    assert!(
        across.contains("d.txt") && !across.contains("error"),
        "{across}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// A fresh folder holding `files`, each with the line `needle`, for `search_files`; `None` without
/// ripgrep. The folder is left to the caller to remove.
fn rg_fixture(files: &[&str]) -> Option<std::path::PathBuf> {
    if !std::process::Command::new("rg")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        eprintln!("rg not installed: skipped");
        return None;
    }
    let root = std::env::temp_dir().join(format!("pipi-registry-rg-fix-{}", Uuid::new_v4()));
    for name in files {
        let p = root.join(name);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, "needle\n").unwrap();
    }
    Some(root)
}

async fn run_in(root: &std::path::Path, tool: &str, args: serde_json::Value) -> String {
    let mut registry = ToolRegistry::new();
    register_builtin_tools(&mut registry);
    let mut request = make_request(tool, args);
    request.work_dir = Some(root.to_string_lossy().to_string());
    request.source = super::super::ToolExecutionSource::AssistantToolCall;
    match registry.execute_with_context(&request, None).await {
        Ok(r) => r.content,
        Err(e) => e.to_string(),
    }
}

/// The test process runs in the crate folder, not in the work dir (as `serve` does not either).
#[tokio::test]
async fn search_files_glob_with_a_folder_works_from_any_cwd() {
    let Some(root) = rg_fixture(&["src/a.ts", "packages/app/src/b.ts", "c.ts"]) else {
        return;
    };
    for (path, a, b) in [
        (".", true, true),
        ("packages/app", false, true),
        ("src", true, false),
    ] {
        let args = serde_json::json!({"pattern": "needle", "path": path, "glob": "src/**/*.ts"});
        let out = run_in(&root, "search_files", args).await;
        assert_eq!(out.contains("src/a.ts:1:"), a, "{path}: {out}");
        assert_eq!(out.contains("app/src/b.ts:1:"), b, "{path}: {out}");
        assert!(!out.contains("c.ts:"), "{path}: {out}");
    }
    let args = serde_json::json!({"pattern": "needle", "glob": "!src/**"});
    let out = run_in(&root, "search_files", args).await;
    assert!(out.contains("c.ts:1:") && !out.contains("a.ts"), "{out}");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn search_files_looks_in_hidden_files_but_not_in_git() {
    let Some(root) = rg_fixture(&[
        ".github/workflows/ci.yml",
        ".env.example",
        ".git/config",
        "wt/.git",
        "ignored.txt",
    ]) else {
        return;
    };
    std::fs::write(root.join(".gitignore"), "ignored.txt\n").unwrap();
    let out = run_in(
        &root,
        "search_files",
        serde_json::json!({"pattern": "needle"}),
    )
    .await;
    assert!(
        out.contains(".github/workflows/ci.yml:1:") && out.contains(".env.example:1:"),
        "{out}"
    );
    for hidden in [".git/config", "wt/.git", "ignored.txt"] {
        assert!(!out.contains(hidden), "{out}");
    }
    let args = serde_json::json!({"pattern": "needle", "glob": "**/*"});
    let out = run_in(&root, "search_files", args).await;
    assert!(
        !out.contains(".git/config") && !out.contains("wt/.git"),
        "{out}"
    );
    let args = serde_json::json!({"pattern": "needle", "path": ".git"});
    let out = run_in(&root, "search_files", args).await;
    assert!(out.contains(".git/config:1:"), "{out}");
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[tokio::test]
async fn search_files_keeps_matches_when_a_folder_is_unreadable() {
    use std::os::unix::fs::PermissionsExt;
    let Some(root) = rg_fixture(&["a.txt", "pgdata/b.txt"]) else {
        return;
    };
    let locked = root.join("pgdata");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    // Root reads it anyway.
    if std::fs::read_dir(&locked).is_err() {
        let out = run_in(
            &root,
            "search_files",
            serde_json::json!({"pattern": "needle"}),
        )
        .await;
        assert!(
            out.starts_with("a.txt:1:needle") && out.contains("first: pgdata"),
            "{out}"
        );
        let out = run_in(
            &root,
            "search_files",
            serde_json::json!({"pattern": "absent"}),
        )
        .await;
        assert!(
            out.starts_with("No matches") && out.contains("first: pgdata"),
            "{out}"
        );
        let args = serde_json::json!({"pattern": "needle", "glob": "a{"});
        let out = run_in(&root, "search_files", args).await;
        assert!(out.contains("ripgrep error"), "{out}");
    }
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn glob_search_of_a_missing_folder_says_so() {
    let root = std::env::temp_dir().join(format!("pipi-registry-glob-missing-{}", Uuid::new_v4()));
    std::fs::create_dir_all(root.join("src")).unwrap();
    let args = serde_json::json!({"pattern": "**/*.ts", "path": "scr"});
    let out = run_in(&root, "glob_search", args).await;
    assert!(out.contains("No such file or folder: scr"), "{out}");
    let _ = std::fs::remove_dir_all(&root);
}

/// A range packed into read_file's `offset` used to fail the call (bench v2 traces, 2026-12-10).
#[tokio::test]
async fn read_file_range_packed_into_offset_is_understood() {
    let mut registry = ToolRegistry::new();
    register_builtin_tools(&mut registry);
    let work_dir = std::env::temp_dir().join(format!("pipi-registry-lenient-{}", Uuid::new_v4()));
    std::fs::create_dir_all(work_dir.join("src")).unwrap();
    let lines: String = (1..=50).map(|i| format!("line {i}\n")).collect();
    std::fs::write(work_dir.join("src/a.py"), &lines).unwrap();
    let wd = work_dir.to_string_lossy().to_string();

    let mut request = make_request(
        "read_file",
        serde_json::json!({"path": "src/a.py", "offset": "10, 12"}),
    );
    request.work_dir = Some(wd);
    request.source = super::super::ToolExecutionSource::AssistantToolCall;
    let r = registry.execute_with_context(&request, None).await.unwrap();
    assert!(!r.is_error, "{}", r.content);
    assert!(
        r.content.starts_with("line 10\nline 11\nline 12\n"),
        "{}",
        r.content
    );
    assert!(!r.content.contains("line 13\n"), "{}", r.content);

    let _ = std::fs::remove_dir_all(work_dir);
}

#[tokio::test]
async fn execute_command_accepts_a_plain_timeout() {
    let mut registry = ToolRegistry::new();
    register_builtin_tools(&mut registry);
    let work_dir = std::env::temp_dir().join(format!("pipi-registry-timeout-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&work_dir).unwrap();
    let wd = work_dir.to_string_lossy().to_string();
    for timeout in [
        serde_json::json!(600),
        serde_json::json!(120000),
        serde_json::json!("30"),
    ] {
        let mut request = make_request(
            "execute_command",
            serde_json::json!({"command": "echo timeout-ok", "timeout": timeout}),
        );
        request.work_dir = Some(wd.clone());
        request.source = super::super::ToolExecutionSource::AssistantToolCall;
        let r = registry.execute_with_context(&request, None).await.unwrap();
        assert!(!r.is_error, "{timeout}: {}", r.content);
        assert!(r.content.contains("timeout-ok"), "{}", r.content);
    }
    let _ = std::fs::remove_dir_all(work_dir);
}

#[tokio::test]
async fn an_approved_command_with_a_plain_timeout_still_matches_its_approval() {
    // The preview records the approved arguments; validation rewrites `timeout` to `timeoutSecs`.
    // Both must see the same arguments, or the approved call fails as an approval mismatch.
    let mut registry = ToolRegistry::new();
    register_builtin_tools(&mut registry);
    let work_dir = std::env::temp_dir().join(format!("pipi-registry-appr-to-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&work_dir).unwrap();
    let args = serde_json::json!({"command": "sleep 0", "timeout": 120000});
    let mut request = make_request("execute_command", args.clone());
    request.work_dir = Some(work_dir.to_string_lossy().to_string());
    request.source = super::super::ToolExecutionSource::AssistantToolCall;
    let preview = crate::tools::execution_policy::preview_request_policy(
        &request,
        &args,
        Some("session-appr-to"),
    )
    .unwrap();
    assert_eq!(preview.decision, "awaiting_confirmation");
    request.approval_token = preview.approval_token;
    let r = registry
        .execute_with_context(&request, Some("session-appr-to"))
        .await
        .unwrap();
    assert!(!r.is_error, "{}", r.content);
    let _ = std::fs::remove_dir_all(work_dir);
}

#[tokio::test]
async fn searching_a_missing_path_says_so_plainly() {
    let mut registry = ToolRegistry::new();
    register_builtin_tools(&mut registry);
    let work_dir = std::env::temp_dir().join(format!("pipi-registry-missing-{}", Uuid::new_v4()));
    std::fs::create_dir_all(work_dir.join("src/utils")).unwrap();
    for tool in ["search_files", "grep_files"] {
        let mut request = make_request(
            tool,
            serde_json::json!({"pattern": "x", "path": "src/utils.rs"}),
        );
        request.work_dir = Some(work_dir.to_string_lossy().to_string());
        request.source = super::super::ToolExecutionSource::AssistantToolCall;
        let r = registry.execute_with_context(&request, None).await.unwrap();
        assert!(r.is_error, "{tool}: {}", r.content);
        assert!(
            r.content
                .contains("No such file or folder: src/utils.rs. Similar names there: src/utils/"),
            "{tool}: {}",
            r.content
        );
    }
    let _ = std::fs::remove_dir_all(work_dir);
}
