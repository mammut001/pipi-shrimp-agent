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

#[tokio::test]
async fn replaced_generation_emits_no_exit() {
    // Detach gen 1, start gen 2, then let gen 1 die: its supervisor sees a
    // newer core and must not report a crash for a live one.
    let (b, rec) = bridge();
    b.start_with(sh("cat >/dev/null")).await.unwrap();
    let mut old = b.0.running.lock().await.take().unwrap();
    let again = format!(
        r#"{ID}
read l; echo "{{\"jsonrpc\":\"2.0\",\"id\":$(idof "$l"),\"result\":\"new\"}}"; cat >/dev/null"#
    );
    b.start_with(sh(&again)).await.unwrap();
    let _ = old.kill.take().unwrap().send(());
    timeout(Duration::from_secs(10), old.done)
        .await
        .expect("old supervisor finished")
        .expect("done signal");
    // The old core's requests fail at once; the new core is untouched.
    assert!(old.pending.is_closed());
    let r = timeout(Duration::from_secs(10), b.request("m", json!({})))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(r, json!("new"));
    assert!(
        rec.events().iter().all(|e| e.0 != EVENT_EXIT),
        "replaced core emitted core-exit: {:?}",
        rec.events()
    );
    // The live core still reports its own stop, exactly once.
    b.stop().await.unwrap();
    let exits: Vec<Value> = rec
        .events()
        .into_iter()
        .filter(|e| e.0 == EVENT_EXIT)
        .map(|e| e.1)
        .collect();
    assert_eq!(exits.len(), 1, "unexpected exits: {exits:?}");
    assert_eq!(exits[0]["reason"], "stopped");
}

#[tokio::test]
async fn stop_then_start_still_reports_the_stop_as_wanted() {
    // Gen 1 is stopped and replaced at once; gen 2 then really crashes. Only
    // gen 2's crash may be reported: gen 1's stop must not look like one, and
    // gen 1's stop flag must not leak into gen 2.
    let (b, rec) = bridge();
    // The grandchild holds both pipes past the supervisor's 500 ms drain
    // timeouts, so gen 1 decides about 1 s after it exits, well after gen 2
    // has started.
    b.start_with(sh("sleep 3 & cat >/dev/null")).await.unwrap();
    let stopper = tokio::spawn({
        let b = b.clone();
        async move { b.stop().await }
    });
    // `stop()` empties the slot, then waits while gen 1 drains its pipes.
    for _ in 0..200 {
        if b.0.running.lock().await.is_none() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    b.start_with(sh("exit 5")).await.unwrap();
    // `stop()` returns once gen 1's supervisor has decided, so its event (if
    // any) is already in; gen 2's crash follows at once.
    stopper.await.unwrap().unwrap();
    for _ in 0..200 {
        if rec
            .events()
            .iter()
            .any(|e| e.0 == EVENT_EXIT && e.1["code"] == 5)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let exits: Vec<Value> = rec
        .events()
        .into_iter()
        .filter(|e| e.0 == EVENT_EXIT)
        .map(|e| e.1)
        .collect();
    // Gen 2's crash is reported once, and nothing claims a crash for the core
    // that was stopped on purpose.
    assert_eq!(
        exits.iter().filter(|e| e["code"] == 5).count(),
        1,
        "gen 2's crash: {exits:?}"
    );
    assert!(
        exits
            .iter()
            .all(|e| e["code"] == 5 || e["reason"] == "stopped"),
        "wanted stop reported as a crash: {exits:?}"
    );
}

#[tokio::test]
async fn stop_closes_stdin_so_the_core_can_clean_up() {
    // The script's last line stands for the core killing its commands at EOF.
    let marker = std::env::temp_dir().join(format!("pipi-bridge-stop-{}", std::process::id()));
    let _ = std::fs::remove_file(&marker);
    let (b, rec) = bridge();
    b.start_with(|| {
        let mut c = sh(r#"cat >/dev/null; : >"$MARKER""#)()?;
        c.env("MARKER", &marker);
        Ok(c)
    })
    .await
    .unwrap();
    // A request still waiting for its answer must not keep the pipe open.
    let waiting = tokio::spawn({
        let b = b.clone();
        async move { b.request("m", json!({})).await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    timeout(Duration::from_secs(10), b.stop())
        .await
        .unwrap()
        .unwrap();
    assert!(
        marker.exists(),
        "the core was killed before it could clean up"
    );
    let _ = std::fs::remove_file(&marker);
    assert!(waiting.await.unwrap().is_err());
    let exit = wait_for(&rec, 1, EVENT_EXIT).await.remove(0);
    assert_eq!(exit, json!({"code": 0, "reason": "stopped"}));
}

#[tokio::test]
async fn stop_kills_a_core_that_ignores_eof() {
    let (b, rec) = bridge();
    b.start_with(sh("exec sleep 30")).await.unwrap();
    timeout(Duration::from_secs(10), b.stop())
        .await
        .expect("stop must not hang")
        .unwrap();
    let exit = wait_for(&rec, 1, EVENT_EXIT).await.remove(0);
    assert_eq!(exit["reason"], "stopped");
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
