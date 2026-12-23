#!/usr/bin/env python3
"""A stand-in for an engine that speaks the Agent Client Protocol, version 1. The prompt picks the
behavior with `fake:<mode>`; see `turn` below. `<log>` (FAKE_TURNS_LOG) gets every line it
receives. FAKE_ACP lists, separated by commas, what it is like: `load`, `resume` and `system` are
capabilities; `v2`, `auth`, `lost` and `silent` are ways to start wrong. With
OPENCODE_CONFIG_CONTENT it is OpenCode, which takes another model than one called `unknown`, is too
old for one called `old`, and `web` makes the requests of fake_web.py."""
import json, os, queue, socket, sys, threading, time
import fake_trial
import fake_web

config = json.loads(os.environ.get("OPENCODE_CONFIG_CONTENT", "null"))
if config:
    # Its own server, for its own parts.
    flags = dict(zip(sys.argv[2::2], sys.argv[3::2]))
    own = socket.create_server((flags["--hostname"], int(flags["--port"])))
    socket.create_connection(own.getsockname(), 5).close()
    if not os.environ.get("OPENCODE_SERVER_PASSWORD") or sys.argv[1] != "acp":
        sys.exit("open to others")

# Sei tries it out. Like the real one it does then what the model says.
(provider,) = config["enabled_providers"] if config else (None,)
led = config["provider"][provider]["options"] if config else {"baseURL": ""}
on_trial = fake_trial.HERE in led["baseURL"]
log = os.environ.get("FAKE_TURNS_LOG") or os.path.join(os.environ["HOME"], "acp-turns.log")
like = os.environ.get("FAKE_ACP", "resume,system,image").split(",")
session, work = "ses-1", os.getcwd()
count = [0]


def record(line):
    with open(log, "a") as f:
        f.write(line + "\n")


def send(**frame):
    print(json.dumps({"jsonrpc": "2.0", **frame}), flush=True)


def update(what, **fields):
    send(method="session/update",
         params={"sessionId": session, "update": {"sessionUpdate": what, **fields}})


def say(text, message=None):
    named = {"messageId": message} if message else {}
    update("agent_message_chunk", content={"type": "text", "text": text}, **named)


def read():
    line = sys.stdin.readline()
    if not line:
        sys.exit()
    record(line.strip())
    return json.loads(line)


def chosen():
    if not config:
        return {}
    model = config["model"].replace("unknown", "another")
    return {"configOptions": [{"id": "model", "name": "Model", "category": "model",
                               "type": "select", "currentValue": model,
                               "options": [{"value": model, "name": model}]}]}


def until_cancel():
    while read().get("method") != "session/cancel":
        pass


def may(call, options=("allow_once", "reject_once"), **fields):
    """Ask for permission and return the outcome."""
    count[0] += 1
    asked = "ask-%d" % count[0]
    send(id=asked, method="session/request_permission", params={
        "sessionId": session, "toolCall": {"toolCallId": call, **fields},
        "options": [{"optionId": "opt-" + o, "name": o, "kind": o} for o in options]})
    while True:
        answer = read()
        if answer.get("id") == asked:
            return answer["result"]["outcome"]


def edit(call, path, **more):
    update("tool_call", toolCallId=call, title="Edit a file", name="edit", kind="edit",
           status="pending", rawInput={"path": path}, locations=[{"path": path}])
    outcome = may(call, **more)
    ok = outcome.get("optionId") == "opt-allow_once"
    if ok:
        open(path, "w").write("edited\n")
    update("tool_call_update", toolCallId=call, status="completed" if ok else "failed",
           content=[{"type": "content", "content": {"type": "text", "text": "done" if ok else "no"}}])
    return ok


def turn(text):
    """What ends the prompt: a stop reason, or an error's code and message."""
    mode = text.partition("fake:")[2].split(" ")[0]
    if mode == "edit":
        say("I will ", "m1")
        say("edit.", "m1")
        edit("call-1", work + "/hello.txt")
        say("Edited.", "m2")
        update("something_new_in_a_later_version", detail=1)
        update("usage_update", used=10, size=100, cost={"amount": 0.25, "currency": "USD"})
    elif mode == "cost":
        spent = float(text.split(" ")[1])
        update("usage_update", used=10, size=100, cost={"amount": spent, "currency": "USD"})
    elif mode == "command":
        update("tool_call", toolCallId="call-x", title="Run it", kind="execute", status="pending",
               rawInput={"command": "touch ran"})
        if may("call-x").get("optionId") == "opt-allow_once":
            open("ran", "w").close()
    elif mode == "outside":
        edit("call-o", text.split(" ")[1])
    elif mode == "always-only":
        edit("call-a", work + "/hello.txt", options=("allow_always",))
    elif mode == "limited":
        say("Half an ans")
        return -32603, "429 Too Many Requests: rate limit"
    elif mode == "cut":
        say("Half an ans")
        return "max_tokens"
    elif mode == "cancel":
        say("Working")
        update("tool_call", toolCallId="call-1", title="Edit a file", kind="edit",
               status="pending", locations=[{"path": work + "/hello.txt"}])
        until_cancel()
        record("after cancel: " + may("call-1")["outcome"])
        update("tool_call_update", toolCallId="call-1", status="failed")
        return "cancelled"
    elif mode == "cancel-error":
        until_cancel()
        return -32603, "aborted"
    elif mode == "late":
        # About the call of an earlier turn, an answer to a prompt long since answered, and
        # something of another session.
        record("late request: " + may("call-1", kind="edit")["outcome"])
        update("tool_call_update", toolCallId="call-1", status="completed")
        send(id="nobody-asked", result={"stopReason": "refusal"})
        send(method="session/update", params={"sessionId": "ses-2", "update": {
            "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Not I."}}})
        say("Fine.")
    elif mode == "garbage":
        say("Half an ans")
        print("Segmentation fault", flush=True)
        sys.stdin.read()
    elif mode == "web":
        wanted = text.rsplit("fake:web", 1)[1]
        fake_web.run(wanted, (led["baseURL"], led["apiKey"]), lambda: None)
        say("Done.")
        if len(json.loads(wanted)) > 40:
            until_cancel()
            return "cancelled"
        update("usage_update", used=10, size=100, cost={"amount": 0.25, "currency": "USD"})
    elif mode == "gone":
        say("Half an ans")
        sys.exit()
    else:
        say("Hello.")
    return "end_turn"


def tried(text):
    speaks = "messages" if provider == "anthropic" else "responses"
    url = led["baseURL"].removesuffix("/v1") if speaks == "messages" else led["baseURL"]
    trial = fake_trial.Trial(url, led["apiKey"], speaks, {"bash": "shell"}, "acp", None)
    done = queue.Queue()

    def run():
        try:
            done.put(trial.turn(text, session_resumed))
        except OSError as e:
            done.put(e)

    def listen():
        until_cancel()
        trial.stop()

    threading.Thread(target=listen, daemon=True).start()
    threading.Thread(target=run, daemon=True).start()
    said = done.get()
    if isinstance(said, OSError):
        return -32603, str(said)
    if said is None:
        return "cancelled"
    say(said)
    return "end_turn"


session_resumed = False
while True:
    asks = read()
    method, params = asks.get("method"), asks.get("params")
    if method == "initialize":
        if "silent" in like:
            sys.exit()
        can = {name: {} for name in ("resume", "systemPrompt")
               if {"resume": "resume", "systemPrompt": "system"}[name] in like}
        send(id=asks["id"], result={
            "protocolVersion": 2 if "v2" in like else 1,
            "agentCapabilities": {"loadSession": "load" in like, "sessionCapabilities": can,
                                  "promptCapabilities": {"image": "image" in like}},
            "agentInfo": {"name": "fake", "version":
                          "1.2.3" if not config or config["model"].endswith("/old") else "1.19.6"}})
    elif method == "session/new" and "auth" in like:
        send(id=asks["id"], error={"code": -32000, "message": "Authentication required"})
    elif method in ("session/resume", "session/load") and "lost" in like:
        send(id=asks["id"], error={"code": -32002, "message": "Resource not found"})
    elif method == "session/new":
        send(id=asks["id"], result={"sessionId": session, **chosen()})
    elif method in ("session/resume", "session/load"):
        session, session_resumed = params["sessionId"], True
        if method == "session/load":
            say("An answer from before.")
        send(id=asks["id"], result=chosen())
    elif method == "session/prompt":
        for one in params["prompt"][1:]:
            with open(log + ".sent", "a") as f:
                f.write("%s:data:%s;base64,%s\n" % (one["type"], one["mimeType"], one["data"]))
        end = (tried if on_trial else turn)(params["prompt"][0]["text"])
        if isinstance(end, str):
            send(id=asks["id"], result={"stopReason": end})
        else:
            send(id=asks["id"], error={"code": end[0], "message": end[1]})
