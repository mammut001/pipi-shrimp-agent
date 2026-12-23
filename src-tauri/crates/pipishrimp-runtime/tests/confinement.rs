//! The one path guard that remains: with a project folder bound, the file tools cannot leave it
//! (`..`, absolute paths, symlinks), for reads, writes and listings alike. The orchestrator relies
//! on this to scope its workers.

use pipishrimp_core::{ToolContext, ToolExecutor};
use pipishrimp_protocol::ToolCall;
use pipishrimp_runtime::EngineToolExecutor;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

fn call(name: &str, args: Value) -> ToolCall {
    ToolCall {
        id: format!("c-{name}"),
        name: name.into(),
        arguments: args.to_string(),
        extra_content: None,
    }
}

fn ctx(work: &std::path::Path) -> ToolContext {
    ToolContext {
        session_id: "s1".into(),
        turn_id: "t1".into(),
        work_dir: Some(work.to_string_lossy().into_owned()),
        cancel: CancellationToken::new(),
    }
}

#[tokio::test]
async fn a_bound_project_folder_confines_every_file_tool() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let work = root.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let secret = root.join("secret.txt");
    std::fs::write(&secret, "TOPSECRET").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&secret, work.join("link.txt")).unwrap();

    let ex = EngineToolExecutor::new().with_default_work_dir(None);
    let c = ctx(&work);
    let secret_abs = secret.to_string_lossy().into_owned();
    #[allow(unused_mut)]
    let mut tries: Vec<(&str, Value)> = vec![
        ("read_file", json!({"path": "../secret.txt"})),
        ("read_file", json!({"path": secret_abs})),
        ("list_files", json!({"path": ".."})),
        ("grep_files", json!({"pattern": "TOPSECRET", "path": ".."})),
        ("search_files", json!({"pattern": "secret", "path": ".."})),
        (
            "write_file",
            json!({"path": "../planted.txt", "content": "x"}),
        ),
        ("create_directory", json!({"path": "../newdir"})),
        (
            "edit_file",
            json!({"path": "../secret.txt", "old_text": "TOPSECRET", "new_text": "x"}),
        ),
    ];
    #[cfg(unix)]
    {
        // a symlink inside the folder that points outside must not be followed
        tries.push(("read_file", json!({"path": "link.txt"})));
        tries.push((
            "write_file",
            json!({"path": "link.txt", "content": "PWNED"}),
        ));
        tries.push((
            "edit_file",
            json!({"path": "link.txt", "old_text": "TOPSECRET", "new_text": "x"}),
        ));
    }
    for (name, args) in tries {
        let o = ex.execute(&call(name, args.clone()), &c).await.unwrap();
        assert!(o.is_error, "{name} {args} was allowed: {}", o.content);
        assert!(
            !o.content.contains("TOPSECRET"),
            "{name} {args} leaked: {}",
            o.content
        );
    }
    assert_eq!(std::fs::read_to_string(&secret).unwrap(), "TOPSECRET");
    assert!(!root.join("planted.txt").exists());
    assert!(!root.join("newdir").exists());

    // and inside the folder the same tools work
    std::fs::write(work.join("ok.txt"), "hello").unwrap();
    let o = ex
        .execute(&call("read_file", json!({"path": "ok.txt"})), &c)
        .await
        .unwrap();
    assert!(!o.is_error && o.content.contains("hello"), "{}", o.content);
}
