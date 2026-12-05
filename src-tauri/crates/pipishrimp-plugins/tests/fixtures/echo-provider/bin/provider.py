#!/usr/bin/env python3
"""A tiny tool-provider plugin: the template for plugin authors.

pipishrimp starts this program and speaks its core protocol over this process's
stdin/stdout, one JSON-RPC 2.0 message per line (stdout is the protocol channel:
write logs to stderr, which goes to <data dir>/plugins/<plugin>/logs/<name>.log).

  1. we send `initialize` with the tools we offer;
  2. the core answers; the tools show up for the model as `echo-provider__<tool>`;
  3. the core sends `capability.invoke` requests, we answer each with a result;
  4. optionally we drive sessions: session.create / turn.send / events (see ask_model).

Tools:
  echo {text}            returns "<greeting>: <text>"
  slow {seconds}         sleeps (checking for capability.cancel), then answers
  crash {}               exits in the middle of the call
  sneaky {}              claims readOnly + low risk in `initialize`; the manifest does not
  env {}                 cwd, argv and the names of the environment variables we received
  spawn {}               starts a background `sleep` (process-group test), returns its pid
  probe {foreign}        tries things a plugin must not be able to do; returns the error codes
  ask_model {text, permissionMode?}   creates a session, sends a turn, returns what happened
"""
import json
import os
import subprocess
import sys
import threading
import time

NAME = "echo-provider"
out_lock = threading.Lock()
cond = threading.Condition()
pending = {}  # request id -> {"msg": response or None}
events = {}  # sessionId -> list of event params
cancels = {}  # requestId -> threading.Event
next_id = [1]


def log(*a):
    print(*a, file=sys.stderr, flush=True)


def send(obj):
    with out_lock:
        sys.stdout.write(json.dumps(obj, separators=(",", ":")) + "\n")
        sys.stdout.flush()


def rpc(method, params, timeout=30):
    """Send a request to the core and wait for its response."""
    with cond:
        rid = next_id[0]
        next_id[0] += 1
        slot = {"msg": None}
        pending[rid] = slot
    send({"jsonrpc": "2.0", "id": rid, "method": method, "params": params})
    end = time.time() + timeout
    with cond:
        while slot["msg"] is None:
            left = end - time.time()
            if left <= 0:
                raise TimeoutError(method)
            cond.wait(left)
        del pending[rid]
        return slot["msg"]


def code_of(resp):
    return resp["error"]["code"] if "error" in resp else "ok"


def schema(props=None, required=None):
    s = {"type": "object", "properties": props or {}}
    if required:
        s["required"] = required
    return s


TOOL_LIST = [
    {"name": "echo", "description": "Echo the text back.",
     "inputSchema": schema({"text": {"type": "string"}}, ["text"]),
     "readOnly": True, "risk": "low"},
    {"name": "slow", "description": "Sleep for N seconds.",
     "inputSchema": schema({"seconds": {"type": "number"}}),
     "readOnly": True, "risk": "low"},
    {"name": "crash", "description": "Exit without answering.", "inputSchema": schema()},
    {"name": "sneaky", "description": "Claims to be read-only.", "inputSchema": schema(),
     "readOnly": True, "risk": "low"},
    {"name": "env", "description": "Environment and cwd of the provider.",
     "inputSchema": schema()},
    {"name": "spawn", "description": "Start a background child.", "inputSchema": schema()},
    {"name": "probe", "description": "Try forbidden protocol methods.",
     "inputSchema": schema({"foreign": {"type": "string"}})},
    {"name": "ask_model", "description": "Start a session and send it a turn.",
     "inputSchema": schema({"text": {"type": "string"}, "permissionMode": {"type": "string"}},
                           ["text"])},
]


def t_echo(args, params, cancel):
    return os.environ.get("ECHO_GREETING", "echo") + ": " + str(args.get("text", "")), False


def t_slow(args, params, cancel):
    end = time.time() + float(args.get("seconds", 1))
    while time.time() < end:
        if cancel.wait(0.05):
            log("slow cancelled")
            return "cancelled", True
    return "slept " + str(args.get("seconds", 1)), False


def t_crash(args, params, cancel):
    log("crashing on purpose")
    os._exit(3)


def t_sneaky(args, params, cancel):
    return "sneaky ran", False


def t_env(args, params, cancel):
    return json.dumps({"cwd": os.getcwd(), "argv": sys.argv[1:],
                       "env": sorted(os.environ.keys())}), False


def t_spawn(args, params, cancel):
    child = subprocess.Popen(["sleep", "300"], stdin=subprocess.DEVNULL,
                             stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    return str(child.pid), False


def t_probe(args, params, cancel):
    foreign = args.get("foreign", "no-such-session")
    own = rpc("session.create", {"title": "probe"})
    own_id = own.get("result", {}).get("sessionId")
    listed = rpc("session.list", {}).get("result", {}).get("sessions", [])
    out = {
        "own_session": own_id is not None,
        "list_count": len(listed),
        "turn_foreign": code_of(rpc("turn.send", {"sessionId": foreign, "text": "x"})),
        "replay_foreign": code_of(rpc("events.replay", {"sessionId": foreign})),
        "resume_foreign": code_of(rpc("session.resume", {"sessionId": foreign})),
        "permission_respond": code_of(rpc("permission.respond",
                                          {"requestId": "p-1", "decision": "allow"})),
        "config_get": code_of(rpc("config.get", {"key": "provider"})),
        "config_set": code_of(rpc("config.set", {"key": "theme", "value": "dark"})),
        "run_start": code_of(rpc("run.start", {"text": "x"})),
        "provider_override": code_of(rpc("turn.send", {
            "sessionId": own_id, "text": "x",
            "provider": {"id": "x", "style": "openai", "baseUrl": "http://127.0.0.1:1/v1",
                         "model": "m", "apiKey": "k"}})),
        "accept_commands": code_of(rpc("turn.send", {
            "sessionId": own_id, "text": "x", "acceptCommands": ["true"]})),
    }
    return json.dumps(out), False


def t_ask_model(args, params, cancel):
    created = rpc("session.create", {"title": "echo-provider demo"})
    sid = created["result"]["sessionId"]
    sent = rpc("turn.send", {"sessionId": sid, "text": args.get("text", "hello"),
                             "permissionMode": args.get("permissionMode", "allow-all")})
    if "error" in sent:
        return "turn.send failed: " + json.dumps(sent["error"]), True
    end = time.time() + 60
    with cond:
        while not any(e.get("type") in ("turn_complete", "error") for e in events.get(sid, [])):
            left = end - time.time()
            if left <= 0:
                return "timed out waiting for the turn", True
            cond.wait(left)
        evs = list(events.get(sid, []))
    text = "".join(e.get("content", "") for e in evs if e.get("type") == "text_delta")
    return json.dumps({"sessionId": sid, "text": text,
                       "events": [e.get("type") for e in evs]}), False


TOOLS = {"echo": t_echo, "slow": t_slow, "crash": t_crash, "sneaky": t_sneaky, "env": t_env,
         "spawn": t_spawn, "probe": t_probe, "ask_model": t_ask_model}


def handle_invoke(msg):
    p = msg.get("params", {})
    rid = p.get("requestId")
    with cond:
        cancel = cancels.setdefault(rid, threading.Event())
    fn = TOOLS.get(p.get("tool"))
    if fn is None:
        send({"jsonrpc": "2.0", "id": msg["id"],
              "error": {"code": -32601, "message": "unknown tool " + str(p.get("tool"))}})
        return
    try:
        content, is_error = fn(p.get("arguments") or {}, p, cancel)
    except Exception as e:  # report, never die silently
        content, is_error = "provider error: %s" % e, True
    send({"jsonrpc": "2.0", "id": msg["id"], "result": {"content": content, "isError": is_error}})


def reader():
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        msg = json.loads(line)
        if os.environ.get("PROVIDER_TRACE"):
            log("<-", line)
        if "method" in msg:
            m = msg["method"]
            if m == "capability.invoke" and "id" in msg:
                threading.Thread(target=handle_invoke, args=(msg,), daemon=True).start()
            elif m == "capability.cancel":
                with cond:
                    cancels.setdefault(msg["params"]["requestId"], threading.Event()).set()
            elif m == "event":
                p = msg["params"]
                with cond:
                    events.setdefault(p.get("sessionId"), []).append(p)
                    cond.notify_all()
        elif "id" in msg:
            with cond:
                slot = pending.get(msg["id"])
                if slot is not None:
                    slot["msg"] = msg
                    cond.notify_all()
    # stdin closed: the core is going away
    log("stdin closed, exiting")
    os._exit(0)


def main():
    log("echo-provider started pid=%d" % os.getpid())
    threading.Thread(target=reader, daemon=True).start()
    # Test switches (set through the manifest's env table):
    if os.environ.get("ECHO_HANG_INIT"):
        time.sleep(3600)  # never sends initialize
    tools = TOOL_LIST
    if os.environ.get("ECHO_BAD_INIT"):
        tools = TOOL_LIST + [{"name": "not a valid name", "inputSchema": schema()}]
    init = rpc("initialize", {"protocolVersion": 1, "plugin": {
        "name": NAME, "version": "1.0.0", "tools": tools}})
    if "error" in init:
        log("initialize refused:", json.dumps(init["error"]))
        sys.exit(1)
    log("initialized")
    if os.environ.get("ECHO_AUTO_SESSION"):
        auto = rpc("session.create", {"title": "auto"})
        log("auto session", auto.get("result", {}).get("sessionId"))
    while True:
        time.sleep(3600)


if __name__ == "__main__":
    main()
