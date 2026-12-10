//! `pipishrimp serve` (the desktop's core) end to end: the Agents panel's `config.set
//! "orchestrator"` reaches config.toml, an invalid value is refused and leaves the file alone, and
//! the provider (API key included) never reaches the file.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

struct Core {
    child: std::process::Child,
    stdin: std::process::ChildStdin,
    out: BufReader<std::process::ChildStdout>,
    next: i64,
}

impl Core {
    fn start(cfg: &std::path::Path, data: &std::path::Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_pipishrimp"))
            .arg("serve")
            .env("PIPISHRIMP_CONFIG_DIR", cfg)
            .env("PIPI_SHRIMP_DATA_DIR", data)
            .env("HOME", data)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        let mut c = Self {
            child,
            stdin,
            out,
            next: 1,
        };
        let r = c.call(
            "initialize",
            json!({"protocolVersion": 1, "client": "desktop", "capabilities": []}),
        );
        assert!(r.get("result").is_some(), "{r}");
        writeln!(c.stdin, r#"{{"jsonrpc":"2.0","method":"initialized"}}"#).unwrap();
        c
    }

    /// The response to one request (notifications in between are skipped).
    fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.next;
        self.next += 1;
        let req = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writeln!(self.stdin, "{req}").unwrap();
        self.stdin.flush().unwrap();
        loop {
            let mut line = String::new();
            assert!(
                self.out.read_line(&mut line).unwrap() > 0,
                "the core exited"
            );
            let v: Value = serde_json::from_str(line.trim()).unwrap();
            if v.get("id") == Some(&json!(id)) {
                return v;
            }
        }
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn the_desktops_orchestrator_settings_are_saved_and_the_key_is_not() {
    let cfg = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let file = cfg.path().join("config.toml");
    std::fs::write(
        &file,
        "provider = \"anthropic\"\nmodel = \"claude-sonnet-5-5\"\n",
    )
    .unwrap();

    let mut core = Core::start(cfg.path(), data.path());
    let r = core.call(
        "config.set",
        json!({"key": "orchestrator", "value": {"enabled": true, "workerModels": {"code": "claude-haiku-5-5"}}}),
    );
    assert!(r.get("result").is_some(), "{r}");
    let r = core.call(
        "config.set",
        json!({"key": "provider", "value": {"id": "anthropic", "style": "anthropic", "baseUrl": "https://api.anthropic.com", "model": "claude-haiku-5-5", "apiKey": "sk-ant-NOT-ON-DISK"}}),
    );
    assert!(r.get("result").is_some(), "{r}");
    // Refused by the core's validation: the file keeps the last good settings.
    let r = core.call(
        "config.set",
        json!({"key": "orchestrator", "value": {"enabled": true, "workerModels": {"wizard": "m"}}}),
    );
    assert!(r.get("error").is_some(), "{r}");

    let text = std::fs::read_to_string(&file).unwrap();
    assert!(text.contains("model = \"claude-sonnet-5-5\""), "{text}");
    assert!(
        text.contains("[orchestrator]") && text.contains("enabled = true"),
        "{text}"
    );
    assert!(text.contains("code = \"claude-haiku-5-5\""), "{text}");
    assert!(!text.contains("wizard"), "{text}");
    assert!(!text.contains("sk-ant"), "{text}");
    drop(core);

    // A restarted core (the desktop opened again) reads them back.
    let mut core = Core::start(cfg.path(), data.path());
    let r = core.call("config.get", json!({"key": "orchestrator"}));
    assert_eq!(
        r["result"]["value"]["workerModels"]["code"],
        json!("claude-haiku-5-5"),
        "{r}"
    );
    assert_eq!(r["result"]["value"]["enabled"], json!(true), "{r}");
}
