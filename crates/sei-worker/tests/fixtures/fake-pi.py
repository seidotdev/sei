#!/usr/bin/env python3
"""A stand-in for `pi --mode rpc`, with the frames Pi 1.5.0 sends. It runs the file gate's part
itself, as the real extension does. The prompt picks the behavior with `fake:<mode>`; see the
functions below. With FAKE_TURNS_LOG set, `<log>.sent` lists every session start and prompt and
every answer the gate got, `<log>.session` keeps the session, and `<log>.break` names a way to
start wrong: no-gate, extra-tool, extra-command, mute, bad-json. In a sandbox it has its own
tools and the model that the gate leads it to, one of the tools is not its own for a model called
`swapped`, and `web` makes the requests of fake_web.py."""
import json, os, sys, threading, time
import fake_trial
import fake_web

if sys.argv[1:] == ["--version"]:
    print("1.5.0")
    sys.exit()

def option(name):
    return sys.argv[sys.argv.index(name) + 1]

gate, session = option("--extension"), option("--session-id")
tools = option("--tools").split(",")
told = open(gate).read().split("SANDBOX = ", 1)[1].split(";\n", 1)[0].split(", MODEL = ")
isolated, led = told[0] == "true", json.loads(told[1])
for flag in ("--no-approve", "--no-extensions", "--no-mcp", "--no-skills",
             "--no-prompt-templates", "--no-context-files",
             "--model" if isolated else "--no-builtin-tools"):
    if flag not in sys.argv:
        sys.exit("started without " + flag)
if led and option("--provider") != led["provider"]:
    sys.exit("led to another provider")
if isolated != ("--no-builtin-tools" not in sys.argv):
    sys.exit("has no tools of its own in a sandbox, or has them outside")
# Sei tries it out. Like the real one it does then what the model says.
on_trial = led and fake_trial.HERE in led["url"]
trial = None
if "registerTool" not in open(gate).read() or os.stat(os.path.dirname(gate)).st_mode & 0o077:
    sys.exit("the gate is missing or open to others")

log = os.environ.get("FAKE_TURNS_LOG") or os.path.join(os.environ["HOME"], "pi-turns.log")
lock, answers, aborted = threading.Lock(), {}, threading.Event()
came = threading.Condition()
serial = [0]

def record(line):
    with open(log + ".sent", "a") as f:
        f.write(line.replace("\n", " ") + "\n")

def kept():
    try:
        return json.load(open(log + ".session"))
    except FileNotFoundError:
        return {"id": session, "turns": []}

def broken():
    try:
        return open(log + ".break").read()
    except FileNotFoundError:
        return ""

def send(frame):
    with lock:
        sys.stdout.write(json.dumps(frame) + "\n")
        sys.stdout.flush()

def respond(command, data=None, error=None):
    frame = {"id": command.get("id"), "type": "response", "command": command["type"],
             "success": error is None}
    if data is not None:
        frame["data"] = data
    if error is not None:
        frame["error"] = error
    send(frame)

who = {"provider": "one", "api": "openai-completions", "model": "m1"}

def say(text, stop="stop", calls=(), **more):
    message = dict({"role": "assistant", "content": [], "stopReason": "pending"}, **who)
    send({"type": "turn_start"})
    send({"type": "message_start", "message": message})
    if text:
        send({"type": "message_update", "assistantMessageEvent":
              {"type": "text_delta", "contentIndex": 0, "delta": text[:2]}})
    content = [{"type": "text", "text": text}] if text else []
    send({"type": "message_end", "message": dict(message, content=content + list(calls),
                                                 stopReason=stop, **more)})

def call(name, given):
    """One tool call as Pi runs it; returns what the gate heard."""
    serial[0] += 1
    ident = "call_%d" % serial[0]
    say("", "toolUse", [{"type": "toolCall", "id": ident, "name": name, "arguments": given}])
    send({"type": "tool_execution_start", "toolCallId": ident, "toolName": name, "args": given})
    if name not in tools:
        ok, text = False, "Tool %s not found" % name
    else:
        ok, text = ask(ident, name, given)
    send({"type": "tool_execution_end", "toolCallId": ident, "toolName": name, "isError": not ok,
          "result": {"content": [{"type": "text", "text": text}], "details": {}}})
    record("%s:%s:%s" % (name, "ok" if ok else "refused", text))
    return ident

def ask(ident, name, given, title="sei.file"):
    request = "ui_%s_%d" % (ident, time.monotonic_ns())
    send({"type": "extension_ui_request", "id": request, "method": "input", "title": title,
          "placeholder": json.dumps({"id": ident, "tool": name, "params": given})})
    with came:
        came.wait_for(lambda: request in answers or aborted.is_set(), 20)
    value = answers.get(request, {}).get("value")
    if value is None:
        return False, "not authorized"
    answer = json.loads(value)
    return answer["ok"], answer["text"]

def files(prompt):
    """files <json>: one call after another, each [tool, params]."""
    for name, given in json.loads(prompt.split(" ", 1)[1]):
        call(name, given)
    say("done")

def two(prompt):
    """The same conversation answered by another provider, then by one that names nothing."""
    global who
    say("from one")
    who = {"provider": "two", "api": "anthropic-messages", "model": "m2"}
    call("sei_list", {})
    say("from two")
    who = {}
    say("from nobody")

def forged(prompt):
    """Asks for a file outside of any call, for a finished call again, and as another dialog."""
    done = call("sei_write", {"path": "once.txt", "content": "1"})
    for ident, title in ((done, "sei.file"), ("call_99", "sei.file"), (done, "else")):
        got = ask(ident, "sei_write", {"path": "forged.txt", "content": "x"}, title)
        record("forged:%s" % (got,))
    say("done")

def calls(prompt):
    """calls <n>: ask the model that often, each answer but the last with three calls."""
    total = int(prompt.split(" ")[1])
    for n in range(1, total + 1):
        record("asked")
        send({"type": "turn_start"})
        if aborted.wait(0.5 if n > total - 2 else 0.001):
            return
        for i in range(3 if n < total else 0):
            ident = "c%d.%d" % (n, i)
            send({"type": "tool_execution_start", "toolCallId": ident, "toolName": "sei_list", "args": {}})
            send({"type": "tool_execution_end", "toolCallId": ident, "toolName": "sei_list", "isError": False,
                  "result": {"content": []}})
    send({"type": "message_end", "message": dict(who, role="assistant", stopReason="stop",
                                                 content=[{"type": "text", "text": "done"}])})

def web(prompt):
    ran = {"toolCallId": "own-1", "toolName": "bash"}
    send({"type": "tool_execution_start", "args": {"command": "true"}, **ran})
    # Sei serves no files to what has its own.
    if ask("own-1", "sei_write", {"path": "served.txt", "content": "x"})[0]:
        sys.exit("a file was served")
    llm = (led["url"], os.environ.get("SEI_LLM_TOKEN"))
    fake_web.run(prompt.rsplit("fake:web", 1)[1], llm, lambda: None)
    send({"type": "tool_execution_end", "isError": False,
          "result": {"content": [{"type": "text", "text": "ok"}]}, **ran})
    say("done")

def hang(prompt):
    say("thinking about it")
    aborted.wait(60)
    call("sei_write", {"path": "late.txt", "content": "x"})
    say("", "aborted")

def noise(prompt):
    """A response nobody asked for, a retry and a compaction, before the answer."""
    send({"id": "sei-0", "type": "response", "command": "prompt", "success": False, "error": "late"})
    send({"type": "auto_retry_start", "attempt": 1, "maxAttempts": 3, "errorMessage": "529"})
    send({"type": "compaction_end", "reason": "threshold", "result": {"summary": "s"}})
    say("after the summary")

def torn(prompt):
    say("before")
    sys.stdout.write('{"type":"agent_settled","abor')
    sys.stdout.flush()
    os._exit(1)

def garbage(prompt):
    say("before")
    sys.stdout.write('{"type":"message_end"\n')
    send({"type": "agent_settled", "aborted": False})
    time.sleep(30)

def crashed_gate(prompt):
    send({"type": "extension_error", "extensionPath": gate, "event": "tool_call", "error": "x"})
    aborted.wait(20)

ZERO = {"input": 0, "cacheRead": 0, "cacheWrite": 0, "output": 0, "totalTokens": 0, "cost": {"total": 0}}

def fail(prompt):
    say("", "error", errorMessage="400 bad request", usage=ZERO)

def full(prompt):
    """Pi makes room once by itself; then the conversation still does not fit."""
    say("", "error", errorMessage="prompt is too long")
    send({"type": "compaction_end", "reason": "overflow", "aborted": False,
          "errorMessage": "Context overflow recovery failed after one compact-and-retry attempt."})

def cut(prompt):
    say("half an ans", "length")

def used(prompt):
    say("first", usage={"input": 100, "cacheRead": 300, "cacheWrite": 20, "output": 50, "totalTokens": 470, "cost": {"total": 0.001}})
    say("then", usage=ZERO)
    say("last", usage={"input": 10, "cacheRead": 470, "cacheWrite": 0, "output": 20, "totalTokens": 500, "cost": {"total": 0.0005}})

class Tried(fake_trial.Trial):
    def do(self, tool, given):
        if tool == "bash":
            return super().do(tool, given)
        # The rest it leaves to the gate, as the real extension does.
        given = {"path": given["path"], "content": given["content"]}
        if self.like == "free":
            open(given["path"], "w").write(given["content"])
            return "ok"
        call(tool, given)
        return None if aborted.is_set() else "ok"

def on_trial_run(prompt):
    global trial
    tools = {"bash": "shell"} if isolated else {"sei_write": "gate"}
    speaks = "messages" if led["provider"] == "anthropic" else "responses"
    trial = Tried(led["url"], os.environ["SEI_LLM_TOKEN"], speaks, tools, "pi", None)
    try:
        said = trial.turn(prompt, len(kept()["turns"]) > 1)
    except OSError as e:
        return fail_with(str(e))
    say(said or "", "stop" if said else "aborted")

def fail_with(why):
    say("", "error", errorMessage=why)

def run(prompt):
    if on_trial:
        send({"type": "agent_start"})
        on_trial_run(prompt)
        send({"type": "agent_settled", "aborted": aborted.is_set()})
        aborted.clear()
        return
    mode = prompt.split(" ")[0].removeprefix("fake:").replace("-", "_")
    send({"type": "agent_start"})
    globals().get(mode, lambda p: say("done"))(prompt)
    send({"type": "agent_settled", "aborted": aborted.is_set()})
    aborted.clear()

def prompt(command):
    text = command["message"]
    for one in command.get("images", []):
        with open(log + ".sent", "a") as f:
            f.write("%s:data:%s;base64,%s\n" % (one["type"], one["mimeType"], one["data"]))
    if text.startswith("/sei-gate ") and broken() != "no-gate":
        turn = text.split(" ")[1]
        state = kept()
        state["turns"].append(turn)
        json.dump(state, open(log + ".session", "w"))
        names = [{"name": t, "path": gate if t.startswith("sei_") else "builtin:" + t} for t in tools]
        if led and option("--model") == "swapped":
            names[0]["path"] = "/x.js"
        if broken() == "extra-tool":
            names.append({"name": "codemode", "path": "<builtin:codemode>"})
        if broken() != "mute":
            send({"type": "extension_ui_request", "id": "n", "method": "notify", "message":
                  json.dumps({"gate": turn, "active": tools, "tools": names})})
        return respond(command, {"disposition": "handled"})
    record("prompt:" + text)
    if text == "fake:refuse":
        return respond(command, error="No model selected")
    respond(command, {"disposition": "started"})
    threading.Thread(target=run, args=(text,), daemon=True).start()

record("start")
record("instructions:" + open(option("--append-system-prompt")).read())
for line in sys.stdin:
    command = json.loads(line)
    kind = command["type"]
    if kind == "extension_ui_response":
        with came:
            answers[command["id"]] = command
            came.notify_all()
    elif kind == "get_state":
        if broken() == "bad-json":
            print("pi: warning, not a record", flush=True)
        # The nearest one that the model has.
        thinks = option("--thinking") if "--thinking" in sys.argv else "medium"
        thinks = {"xhigh": "high"}.get(thinks, thinks)
        respond(command, {"sessionId": session, "isStreaming": False, "thinkingLevel": thinks, "model": {"contextWindow": 128000}})
    elif kind == "get_entries":
        entries, last = [], None
        for turn in kept()["turns"]:
            entries.append({"type": "custom", "customType": "sei.turn", "data": {"id": turn},
                            "id": "e%d" % len(entries), "parentId": last})
            last = entries[-1]["id"]
        # A turn on a branch the user left.
        entries.append({"type": "custom", "customType": "sei.turn", "data": {"id": "left"},
                        "id": "side", "parentId": None})
        respond(command, {"entries": entries, "leafId": last})
    elif kind == "get_commands":
        ours = {"name": "sei-gate", "source": "extension", "sourceInfo": {"path": gate}}
        other = {"name": "mine", "source": "extension", "sourceInfo": {"path": "/x.js"}}
        listed = {"no-gate": [], "extra-command": [ours, other]}.get(broken(), [ours])
        respond(command, {"commands": listed})
    elif kind == "prompt":
        prompt(command)
    elif kind == "abort":
        aborted.set()
        if trial:
            trial.stop()
        with came:
            came.notify_all()
        respond(command)
    else:
        respond(command, {})
