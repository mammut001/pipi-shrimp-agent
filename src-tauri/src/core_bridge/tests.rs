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
    b.start_with(|| Err("must not spawn twice".into()))
        .await
        .unwrap();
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
async fn non_utf8_line_does_not_stop_the_reader() {
    // `lines()` used to return Err on the first bad byte and never read again.
    let script = r#"
printf '\377\n{"jsonrpc":"2.0","method":"event","params":{"sessionId":"s1","turnId":"t1","seq":1,"type":"text_delta","content":"after-bad"}}\n\377{"jsonrpc":"2.0","method":"event","params":{"type":"skip"}}\n{"jsonrpc":"2.0","method":"event","params":{"sessionId":"s1","turnId":"t1","seq":2,"type":"text_delta","content":"tail"}}\n'
cat >/dev/null
"#;
    let (b, rec) = bridge();
    b.start_with(sh(script)).await.unwrap();
    let ev = wait_for(&rec, 2, EVENT_CORE).await;
    let contents: Vec<_> = ev.iter().filter_map(|v| v["content"].as_str()).collect();
    assert_eq!(contents, vec!["after-bad", "tail"]);
    b.stop().await.unwrap();
}

#[tokio::test]
async fn child_exit_fails_pending_emits_exit_and_allows_restart() {
    let (b, rec) = bridge();
    b.start_with(sh("read l; exit 3")).await.unwrap();
    let err = timeout(Duration::from_secs(10), b.request("m", json!({})))
        .await
        .unwrap()
        .unwrap_err();
    assert!(serde_json::from_str::<Value>(&err).unwrap()["message"]
        .as_str()
        .is_some());
    for _ in 0..100 {
        if rec.events().iter().any(|e| e.0 == EVENT_EXIT) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let exit = rec
        .events()
        .into_iter()
        .find(|e| e.0 == EVENT_EXIT)
        .expect("core-exit");
    assert_eq!(exit.1["code"], 3);
    // after exit, requests fail fast and start respawns
    assert!(b.request("m", json!({})).await.is_err());
    let again = format!(
        r#"{ID}
read l; echo "{{\"jsonrpc\":\"2.0\",\"id\":$(idof "$l"),\"result\":\"again\"}}"; cat >/dev/null"#
    );
    b.start_with(sh(&again)).await.unwrap();
    let r = timeout(Duration::from_secs(10), b.request("m", json!({})))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(r, json!("again"));
    b.stop().await.unwrap();
    let last = rec
        .events()
        .into_iter()
        .filter(|e| e.0 == EVENT_EXIT)
        .last()
        .unwrap();
    assert_eq!(last.1["reason"], "stopped");
}

#[tokio::test]
async fn request_before_start_errors() {
    let (b, _) = bridge();
    let e = b.request("m", json!({})).await.unwrap_err();
    assert!(e.contains("not started"));
    b.stop().await.unwrap();
}

async fn wait_for(rec: &Rec, n: usize, event: &str) -> Vec<Value> {
    for _ in 0..200 {
        let got: Vec<Value> = rec
            .events()
            .into_iter()
            .filter(|e| e.0 == event)
            .map(|e| e.1)
            .collect();
        if got.len() >= n {
            return got;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("timed out waiting for {n} `{event}` events");
}

#[tokio::test]
async fn core_requests_are_emitted_and_responses_written_back() {
    // The child sends a core->client request (id AND method, numeric id that
    // would collide with a pending response id), a capability.cancel
    // notification, then echoes the next lines it receives as events.
    let script = r#"
echo '{"jsonrpc":"2.0","id":1,"method":"capability.invoke","params":{"tool":"browser_get_page"}}'
echo '{"jsonrpc":"2.0","method":"capability.cancel","params":{"requestId":"cap-1"}}'
read r; echo "{\"jsonrpc\":\"2.0\",\"method\":\"event\",\"params\":{\"echo\":$r}}"
read r; echo "{\"jsonrpc\":\"2.0\",\"method\":\"event\",\"params\":{\"echo\":$r}}"
cat >/dev/null"#;
    let (b, rec) = bridge();
    b.start_with(sh(script)).await.unwrap();
    let reqs = wait_for(&rec, 2, EVENT_REQUEST).await;
    assert_eq!(
        reqs[0],
        json!({"id": 1, "method": "capability.invoke", "params": {"tool": "browser_get_page"}})
    );
    // notification: no id
    assert_eq!(
        reqs[1],
        json!({"method": "capability.cancel", "params": {"requestId": "cap-1"}})
    );
    // nothing was mistaken for an event/response
    assert!(rec.events().iter().all(|e| e.0 != EVENT_CORE));

    b.respond(json!(1), Ok(json!({"content": "PAGE", "isError": false})))
        .await
        .unwrap();
    b.respond(
        json!("cap-2"),
        Err(json!({"code": -32003, "message": "no browser", "data": {"a": 1}})),
    )
    .await
    .unwrap();
    let echoes = wait_for(&rec, 2, EVENT_CORE).await;
    assert_eq!(
        echoes[0]["echo"],
        json!({"jsonrpc": "2.0", "id": 1, "result": {"content": "PAGE", "isError": false}})
    );
    assert_eq!(
        echoes[1]["echo"],
        json!({"jsonrpc": "2.0", "id": "cap-2", "error": {"code": -32003, "message": "no browser", "data": {"a": 1}}})
    );
    b.stop().await.unwrap();
}

#[tokio::test]
async fn respond_normalizes_bad_errors_and_rejects_bad_ids_and_stopped_core() {
    let script = r#"read r; echo "{\"jsonrpc\":\"2.0\",\"method\":\"event\",\"params\":{\"echo\":$r}}"; cat >/dev/null"#;
    let (b, rec) = bridge();
    assert!(b
        .respond(json!("x"), Ok(json!(null)))
        .await
        .unwrap_err()
        .contains("not started"));
    b.start_with(sh(script)).await.unwrap();
    assert!(b
        .respond(json!({"no": "good"}), Ok(json!(null)))
        .await
        .is_err());
    assert!(b.respond(Value::Null, Ok(json!(null))).await.is_err());
    b.respond(json!("cap-9"), Err(json!("plain string failure")))
        .await
        .unwrap();
    let echo = wait_for(&rec, 1, EVENT_CORE).await.remove(0);
    assert_eq!(echo["echo"]["error"]["code"], -32603);
    assert_eq!(echo["echo"]["error"]["message"], "plain string failure");
    b.stop().await.unwrap();
}
