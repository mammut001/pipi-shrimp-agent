import json, sys, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
LOG = open(sys.argv[2], "a") if len(sys.argv) > 2 else None
class H(BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def do_GET(self):
        body = json.dumps({"data": [{"id": "fake-orch", "created": 2}, {"id": "fake-worker", "created": 1}]}).encode()
        self.send_response(200); self.send_header("Content-Type", "application/json"); self.send_header("Content-Length", str(len(body))); self.end_headers(); self.wfile.write(body)
    def do_POST(self):
        n = int(self.headers.get("Content-Length", 0)); raw = self.rfile.read(n).decode()
        body = json.loads(raw)
        tools = [t.get("function", {}).get("name") for t in body.get("tools", []) or []]
        model = body.get("model")
        msgs = body.get("messages", [])
        last_user = next((m for m in reversed(msgs) if m.get("role") == "user"), {})
        last_text = json.dumps(last_user.get("content", ""))
        has_tool_result = any(m.get("role") == "tool" for m in msgs) or "__TOOL_RESULT__" in raw
        kind = "orchestrator" if "spawn_agent" in tools else "worker"
        self.send_response(200); self.send_header("Content-Type", "text/event-stream"); self.end_headers()
        def ev(d): self.wfile.write(("data: " + json.dumps(d) + "\n\n").encode()); self.wfile.flush()
        def chunk(delta, fin=None, usage=None):
            c = {"id": "c1", "object": "chat.completion.chunk", "model": model, "choices": [{"index": 0, "delta": delta, "finish_reason": fin}]}
            if usage: c["usage"] = usage
            ev(c)
        usage = {"prompt_tokens": 100, "completion_tokens": 20, "total_tokens": 120}
        if kind == "orchestrator" and "agent-result" in last_text:
            action = "final"
            for t in ["All ", "workers ", "reported ", "back. ", "Done."]: chunk({"content": t}); time.sleep(0.05)
            chunk({}, "stop", usage)
        elif kind == "orchestrator" and not has_tool_result:
            action = "spawn"
            calls = [("call_a", {"role": "explore", "task": "Map the auth module and list its files."}),
                     ("call_b", {"role": "code", "task": "Create the file notes.txt containing: hello from worker."})]
            for i, (cid, args) in enumerate(calls):
                chunk({"tool_calls": [{"index": i, "id": cid, "type": "function", "function": {"name": "spawn_agent", "arguments": json.dumps(args)}}]})
            chunk({}, "tool_calls", usage)
        elif kind == "orchestrator":
            action = "wait-text"
            for t in ["Two workers ", "are running; ", "I will wait."]: chunk({"content": t}); time.sleep(0.05)
            chunk({}, "stop", usage)
        else:
            action = "worker"
            time.sleep(float(__import__("os").environ.get("WORKER_DELAY","1.2")))
            for t in [f"Worker ({model}) finished. ", "Files touched: none. ", "Findings: ok."]: chunk({"content": t}); time.sleep(0.05)
            chunk({}, "stop", usage)
        self.wfile.write(b"data: [DONE]\n\n"); self.wfile.flush()
        if LOG: LOG.write(f"{kind} model={model} action={action} tools={tools}\n"); LOG.flush()
ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), H).serve_forever()
