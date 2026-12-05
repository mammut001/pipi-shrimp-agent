"""Fake OpenAI-compatible streaming server for tools/gen-orchestrator-wire.sh (stdlib only).
Prints its port on stdout. Main agent (its tool list has spawn_agent): spawns three workers, then
wait_agents, then a final text. Workers: task 'ECHO' runs execute_command, 'FAIL' gets HTTP 400,
anything else answers with a short text."""
import json
import sys
import threading
from http.server import BaseHTTPRequestHandler, HTTPServer

lock = threading.Lock()
main_calls = [0]


def chunk(delta, finish=None, usage=None):
    c = {"id": "x", "model": "fake-model", "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}
    if usage:
        c["usage"] = usage
    return "data: " + json.dumps(c) + "\n\n"


def tool_call(i, cid, name, args):
    return {"tool_calls": [{"index": i, "id": cid, "type": "function",
                            "function": {"name": name, "arguments": json.dumps(args)}}]}


def stream(text, calls, usage):
    out = []
    if text:
        out.append(chunk({"role": "assistant", "content": text}))
    for i, (cid, name, args) in enumerate(calls):
        out.append(chunk(tool_call(i, cid, name, args)))
    out.append(chunk({}, "tool_calls" if calls else "stop", usage))
    out.append("data: [DONE]\n\n")
    return "".join(out).encode()


def first_user(body):
    for m in body["messages"]:
        if m["role"] == "user":
            c = m["content"]
            return c if isinstance(c, str) else json.dumps(c)
    return ""


class H(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        names = [t["function"]["name"] for t in body.get("tools") or []]
        has_tool_result = any(m["role"] == "tool" for m in body["messages"])
        if "spawn_agent" in names:
            with lock:
                main_calls[0] += 1
                n = main_calls[0]
            if n == 1:
                spawn = lambda i, role, task: ("call_s%d" % i, "spawn_agent", {"role": role, "task": task})
                data = stream("Delegating.", [
                    spawn(1, "general", "ECHO: run a command and report"),
                    spawn(2, "review", "Summarize the test layout"),
                    spawn(3, "explore", "FAIL: this worker is made to fail"),
                ], {"prompt_tokens": 900, "completion_tokens": 40})
            elif n == 2:
                data = stream("", [("call_w", "wait_agents", {})], {"prompt_tokens": 1100, "completion_tokens": 8})
            else:
                data = stream("All workers reported back.", [], {"prompt_tokens": 1500, "completion_tokens": 12})
        else:
            task = first_user(body)
            if "FAIL" in task:
                err = json.dumps({"error": {"message": "bad request (fake)"}}).encode()
                self.send_response(400)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(err)))
                self.end_headers()
                self.wfile.write(err)
                return
            if "ECHO" in task and not has_tool_result:
                data = stream("Running it.", [("call_e", "execute_command", {"command": "echo hi"})],
                              {"prompt_tokens": 300, "completion_tokens": 10})
            else:
                data = stream("Done: all good.", [], {"prompt_tokens": 400, "completion_tokens": 6})
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


srv = HTTPServer(("127.0.0.1", 0), H)
print(srv.server_address[1])
sys.stdout.flush()
srv.serve_forever()
