#!/usr/bin/env python3
"""A stand-in for `codex app-server` over stdio. FAKE_CODEX picks the behavior:
edit (write hello.txt), env (dump the environment, then edit), ask (request a command
approval), noisy (flood stderr, start a grandchild, then never finish), crash (flood stderr
and exit before the handshake)."""
import json, os, subprocess, sys

mode = os.environ.get("FAKE_CODEX", "edit")
cwd = os.getcwd()

def send(message):
    sys.stdout.write(json.dumps(message) + "\n")
    sys.stdout.flush()

def note(name, text):
    with open(os.path.join(cwd, name), "w") as f:
        f.write(text)

def finish(status):
    send({"method": "turn/completed", "params": {"threadId": "t1", "turn": {"id": "u1", "status": status, "items": []}}})

def edit():
    with open(os.path.join(cwd, "hello.txt"), "w") as f:
        f.write("hello\n")
    # A file that was already dirty before the turn changes again.
    if os.path.exists(os.path.join(cwd, "notes.txt")):
        with open(os.path.join(cwd, "notes.txt"), "a") as f:
            f.write("more\n")
    item = lambda i: {"method": "item/completed", "params": {"threadId": "t1", "turnId": "u1", "item": i}}
    send(item({"type": "fileChange", "id": "i1", "changes": [{"path": "hello.txt", "kind": "add"}]}))
    send(item({"type": "agentMessage", "id": "i2", "text": "done"}))
    finish("completed")

for line in sys.stdin:
    message = json.loads(line)
    method, ident = message.get("method"), message.get("id")
    if method == "initialize":
        if mode in ("noisy", "crash"):
            sys.stderr.write("x" * 200_000 + "\nTAIL-MARKER\n")
            sys.stderr.flush()
        if mode == "crash":
            sys.exit(1)
        if mode == "noisy":
            child = subprocess.Popen(["sleep", "300"], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            note("grandchild", str(child.pid))
        send({"id": ident, "result": {"userAgent": "codex_cli_rs/0.179.0 (fake)"}})
    elif method == "thread/start":
        send({"id": ident, "result": {"thread": {"id": "t1"}}})
    elif method == "turn/start":
        send({"id": ident, "result": {"turn": {"id": "u1", "status": "inProgress", "items": []}}})
        sys.stderr.write("log line on stderr only\n")
        sys.stderr.flush()
        if mode == "env":
            note("env.json", json.dumps(dict(os.environ)))
            edit()
        elif mode == "edit":
            edit()
        elif mode == "ask":
            send({"id": "s1", "method": "item/commandExecution/requestApproval",
                  "params": {"threadId": "t1", "turnId": "u1", "itemId": "i1", "command": "touch ran.txt", "cwd": "/"}})
    elif method == "turn/interrupt":
        send({"id": ident, "result": {}})
        finish("interrupted")
    elif ident == "s1":
        decision = message.get("result", {}).get("decision", "error")
        note("decision", decision)
        if decision == "accept":
            note("ran.txt", "")
