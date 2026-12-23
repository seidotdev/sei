#!/usr/bin/env python3
"""A stand-in for a tool server over stdio. It writes its process ID and that of a child it leaves
running to $FAKE_MCP. `echo` gives its text back with $FAKE_KEY behind it; `slow` never answers."""
import json, os, subprocess, sys

child = subprocess.Popen(["sleep", "300"], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL)
with open(os.environ["FAKE_MCP"], "w") as f:
    f.write("%d %d" % (os.getpid(), child.pid))

def tool(name, about):
    return {"name": name, "description": about, "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}}

for line in sys.stdin:
    message = json.loads(line)
    ident, method = message.get("id"), message.get("method")
    result = None
    if method == "initialize":
        result = {"protocolVersion": message["params"]["protocolVersion"], "capabilities": {"tools": {}},
                  "serverInfo": {"name": "fake", "version": "1"}}
    elif method == "tools/list":
        result = {"tools": [tool("echo", "Says it again"), tool("slow", "Takes long")]}
    elif method == "tools/call" and message["params"]["name"] == "echo":
        said = message["params"]["arguments"]["text"] + " " + os.environ["FAKE_KEY"]
        result = {"content": [{"type": "text", "text": said}]}
    if ident is not None and result is not None:
        print(json.dumps({"jsonrpc": "2.0", "id": ident, "result": result}), flush=True)
