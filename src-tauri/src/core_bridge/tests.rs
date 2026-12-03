use super::*;
use std::time::Duration;
use tokio::time::timeout;

#[derive(Default)]
struct Rec(Mutex<Vec<(String, Value)>>);
impl CoreEmitter for Rec {
    fn emit(&self, event: &str, payload: Value) {
        self.0.lock().unwrap().push((event.to_string(), payload));
    }
}
impl Rec {
    fn events(&self) -> Vec<(String, Value)> {
        self.0.lock().unwrap().clone()
    }
}

fn sh(script: &str) -> impl FnOnce() -> Result<Command, String> + '_ {
    move || {
        let mut c = Command::new("sh");
        c.arg("-c").arg(script);
        Ok(c)
    }
}

// Request lines are `{"id":N,"jsonrpc":...`; pull N out in plain sh.
const ID: &str = r#"idof() { x=${1#\{\"id\":}; echo "${x%%,*}"; }"#;

fn bridge() -> (CoreBridge, Arc<Rec>) {
    let rec = Arc::new(Rec::default());
    (CoreBridge::new(rec.clone()), rec)
}

#[tokio::test]
async fn correlates_out_of_order_responses_and_errors() {
    let script = format!(
        r#"{ID}
read a; read b; read c
ia=$(idof "$a"); ib=$(idof "$b"); ic=$(idof "$c")
echo "{{\"jsonrpc\":\"2.0\",\"id\":$ib,\"result\":\"second\"}}"
echo "{{\"jsonrpc\":\"2.0\",\"id\":$ic,\"error\":{{\"code\":-32602,\"message\":\"bad\",\"data\":{{\"x\":1}}}}}}"
echo "{{\"jsonrpc\":\"2.0\",\"id\":$ia,\"result\":{{\"ok\":true}}}}"
cat >/dev/null"#
    );
    let (b, _) = bridge();
    b.start_with(sh(&script)).await.unwrap();
    let (r1, r2, r3) = timeout(Duration::from_secs(10), async {
        tokio::join!(
            b.request("m1", json!({})),
            async {
                tokio::time::sleep(Duration::from_millis(50)).await;
                b.request("m2", json!({})).await
            },
            async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                b.request("m3", json!({})).await
            },
        )
    })
    .await
    .unwrap();
    assert_eq!(r1.unwrap(), json!({"ok": true}));
    assert_eq!(r2.unwrap(), json!("second"));
    let e: Value = serde_json::from_str(&r3.unwrap_err()).unwrap();
    assert_eq!(e["code"], -32602);
    assert_eq!(e["message"], "bad");
    assert_eq!(e["data"]["x"], 1);
    b.stop().await.unwrap();
}

#[tokio::test]
async fn forwards_events_and_lagged_and_start_is_idempotent() {
    let script = r#"
echo '{"jsonrpc":"2.0","method":"event","params":{"sessionId":"s1","turnId":"t1","seq":1,"type":"text_delta","content":"hi"}}'
echo 'not json'
echo '{"jsonrpc":"2.0","method":"events.lagged","params":{"skipped":3}}'
cat >/dev/null"#;
    let (b, rec) = bridge();
    b.start_with(sh(script)).await.unwrap();
    // second start must not spawn (this factory would fail)
    b.start_with(|| Err("must not spawn twice".into())).await.unwrap();
    for _ in 0..100 {
        if rec.events().len() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let ev = rec.events();
    assert_eq!(ev[0].0, EVENT_CORE);
    assert_eq!(ev[0].1["type"], "text_delta");
    assert_eq!(ev[0].1["sessionId"], "s1");
    assert_eq!(ev[1].1, json!({"type": "events_lagged", "skipped": 3}));
    b.stop().await.unwrap();
}

#[tokio::test]
async fn child_exit_fails_pending_emits_exit_and_allows_restart() {
    let (b, rec) = bridge();
    b.start_with(sh("read l; exit 3")).await.unwrap();
    let err = timeout(Duration::from_secs(10), b.request("m", json!({}))).await.unwrap().unwrap_err();
    assert!(serde_json::from_str::<Value>(&err).unwrap()["message"].as_str().is_some());
    for _ in 0..100 {
        if rec.events().iter().any(|e| e.0 == EVENT_EXIT) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let exit = rec.events().into_iter().find(|e| e.0 == EVENT_EXIT).expect("core-exit");
    assert_eq!(exit.1["code"], 3);
    // after exit, requests fail fast and start respawns
    assert!(b.request("m", json!({})).await.is_err());
    let again = format!(
        r#"{ID}
read l; echo "{{\"jsonrpc\":\"2.0\",\"id\":$(idof "$l"),\"result\":\"again\"}}"; cat >/dev/null"#
    );
    b.start_with(sh(&again)).await.unwrap();
    let r = timeout(Duration::from_secs(10), b.request("m", json!({}))).await.unwrap().unwrap();
    assert_eq!(r, json!("again"));
    b.stop().await.unwrap();
    let last = rec.events().into_iter().filter(|e| e.0 == EVENT_EXIT).last().unwrap();
    assert_eq!(last.1["reason"], "stopped");
}

#[tokio::test]
async fn request_before_start_errors() {
    let (b, _) = bridge();
    let e = b.request("m", json!({})).await.unwrap_err();
    assert!(e.contains("not started"));
    b.stop().await.unwrap();
}
