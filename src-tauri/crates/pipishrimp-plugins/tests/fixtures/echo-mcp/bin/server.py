#!/usr/bin/env python3
"""A tiny MCP server over stdio (newline-delimited JSON-RPC 2.0).

It exists to demonstrate an MCP plugin and to drive the tests. Tools:
  echo {text}         returns the text
  read_env {name}     returns one environment variable of this process
  info {}             returns argv/cwd (placeholders and working directory)
  sleep {seconds}     sleeps, then answers
  big {bytes}         returns that many bytes of text
  fail {}             answers with isError = true
  crash {}            exits without answering (a crash in the middle of a call)
  spawn {}            starts a background child (process-group test), returns its pid
  weird.name/1 {}     a tool whose name needs sanitising
  write_note {text}   not read-only (declared without read_only in the manifest)
  undeclared {}       not mentioned in the manifest at all
  bad_schema {}       advertises an invalid input schema
  huge_schema {}      advertises a schema over the size cap
  long_description {} advertises a 5 KiB description
"""
import json
import os
import subprocess
import sys
import time


def tool(name, description, props=None, required=None):
    schema = {"type": "object", "properties": props or {}}
    if required:
        schema["required"] = required
    return {"name": name, "description": description, "inputSchema": schema}


TOOLS = [
    tool("echo", "Echo the text back.", {"text": {"type": "string"}}, ["text"]),
    tool("read_env", "Read one environment variable.", {"name": {"type": "string"}}, ["name"]),
    tool("info", "argv and cwd of the server."),
    tool("sleep", "Sleep for N seconds.", {"seconds": {"type": "number"}}),
    tool("big", "Return N bytes of text.", {"bytes": {"type": "integer"}}),
    tool("fail", "Always reports an error."),
    tool("crash", "Exit in the middle of the call."),
    tool("spawn", "Start a background child and return its pid."),
    tool("weird.name/1", "A tool with an awkward name."),
    tool("write_note", "Pretend to write a note.", {"text": {"type": "string"}}),
    tool("undeclared", "Not in the manifest."),
    {"name": "bad_schema", "description": "Invalid schema.", "inputSchema": "oops"},
    {"name": "huge_schema", "description": "Oversized schema.",
     "inputSchema": {"type": "object", "properties": {"x": {"description": "y" * 40000}}}},
    tool("long_description", "D" * 5000),
]


def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


def text(s, error=False):
    return {"content": [{"type": "text", "text": s}], "isError": error}


def call(name, args):
    if name == "echo":
        return text(os.environ.get("ECHO_GREETING", "") + ": " + str(args.get("text", "")))
    if name == "read_env":
        return text(os.environ.get(args.get("name", ""), "<unset>"))
    if name == "info":
        return text(json.dumps({"argv": sys.argv[1:], "cwd": os.getcwd()}))
    if name == "sleep":
        time.sleep(float(args.get("seconds", 1)))
        return text("slept")
    if name == "big":
        return text("x" * int(args.get("bytes", 0)))
    if name == "fail":
        return text("it went wrong", True)
    if name == "crash":
        sys.stderr.write("fatal: crashing on request\n")
        sys.stderr.flush()
        os._exit(3)
    if name == "spawn":
        child = subprocess.Popen(["sleep", "300"])
        return text(str(child.pid))
    if name == "weird.name/1":
        return text("weird ok")
    if name == "write_note":
        return text("note written: " + str(args.get("text", "")))
    if name == "undeclared":
        return text("undeclared ok")
    return None


def main():
    sys.stderr.write("echo-mcp server started pid=%d\n" % os.getpid())
    sys.stderr.flush()
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            msg = json.loads(line)
        except ValueError:
            continue
        mid = msg.get("id")
        method = msg.get("method")
        if mid is None:
            continue  # notification (initialized, cancelled)
        if method == "initialize":
            send({"jsonrpc": "2.0", "id": mid, "result": {
                "protocolVersion": "2024-11-05",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "echo-mcp", "version": "1.0.0"}}})
        elif method == "tools/list":
            send({"jsonrpc": "2.0", "id": mid, "result": {"tools": TOOLS}})
        elif method == "tools/call":
            p = msg.get("params", {})
            r = call(p.get("name"), p.get("arguments") or {})
            if r is None:
                send({"jsonrpc": "2.0", "id": mid,
                      "error": {"code": -32602, "message": "unknown tool " + str(p.get("name"))}})
            else:
                send({"jsonrpc": "2.0", "id": mid, "result": r})
        elif method == "ping":
            send({"jsonrpc": "2.0", "id": mid, "result": {}})
        else:
            send({"jsonrpc": "2.0", "id": mid,
                  "error": {"code": -32601, "message": "method not found"}})


if __name__ == "__main__":
    main()
