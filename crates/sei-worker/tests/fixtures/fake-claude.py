#!/usr/bin/env python3
"""A stand-in for `claude` over stream-json, with the frames Claude Code 2.1.354 sends. The
prompt picks the behavior with `fake:<mode>`: edit (write hello.txt), ask (request a command),
unsure (the same for one it cannot read beforehand; $FAKE_TURNS_LOG.settings adds to its settings, and
`asks` in there to the request),
hang (start a command, then wait to be interrupted), leave (end the turn with a command still
running, which ends once $FAKE_TURNS_LOG.go exists; then answer that on its own), retry
(report a retry, compact, and send the end of something else before the prompt's own), vanish
(take the prompt and exit), diary (call the host tool named after `fake:diary` with the JSON
arguments behind it), error (fail as the JSON behind it says), used (two requests, with what
they used), calls (ask the model as often as $FAKE_TURNS_LOG.calls says, each answer but the last
with three commands, and stop before --max-turns is passed), repeats (the same number of requests
that broke off, each made again), web (make the requests behind it, see fake_web.py). With FAKE_TURNS_LOG set, `<log>.sent` lists every session start,
instruction and prompt, and `<log>.claude` every process."""
import json, os, queue, sys, threading, time, uuid
sys.dont_write_bytecode = True
import fake_trial
import fake_web

if sys.argv[1:] == ["--version"]:
    print("2.1.355 (Claude Code)")
    sys.exit()

# A repository's settings run commands unasked, so only its CLAUDE.md may be loaded. A Bot has no
# repository, and what it goes by is told.
adds = any(a.startswith("--add-dir=") and os.path.samefile(a[10:], ".") for a in sys.argv)
if ("--setting-sources=user" not in sys.argv or adds == ("--tools=" in sys.argv)
        or os.environ.get("CLAUDE_CODE_ADDITIONAL_DIRECTORIES_CLAUDE_MD") != "1"):
    sys.exit("started without the repository's instructions, or with its settings")

if "--fork-session" in sys.argv:
    print("claude screen", *(a for a in sys.argv if a.startswith("--resume=")), flush=True)
    input()
    sys.exit()

log = os.environ.get("FAKE_TURNS_LOG")
# A Bot is given none of a project's variables.
a_bot = os.path.basename(os.path.dirname(os.getcwd())) == "bots"
if a_bot:
    if "--tools=" not in sys.argv:
        sys.exit("a Bot was started with tools of its own")
    log = log or os.path.join(os.getcwd(), "turns.log")
aside = a_bot and os.path.basename(os.getcwd()) == "aside"

def given():
    settings = next(a[11:] for a in sys.argv if a.startswith("--settings="))
    return json.loads(settings if settings.startswith("{") else open(settings).read())

def led():
    # Settings come before the environment.
    settings = given()
    env = settings.get("env", {})
    if fake_trial.HERE in env.get("ANTHROPIC_BASE_URL", "") and not settings.get("disableAllHooks"):
        sys.exit("the user's hooks would run in a trial")
    return env.get("ANTHROPIC_BASE_URL"), env.get("ANTHROPIC_AUTH_TOKEN")

def of_the_user():
    path = (log or "") + ".settings"
    return json.load(open(path)) if os.path.exists(path) else {}

def goes_by():
    # What was given comes with what the user set. Lists are joined, so none can be emptied.
    settings, more = given(), of_the_user()
    managed = more.pop("managed", {})
    for key in {**more, **managed}:
        settings[key] = {**more.get(key, {}), **settings.get(key, {}), **managed.get(key, {})}
    # An effort it does not know makes way for the usual one, without a word.
    effort = next((a[9:] for a in sys.argv if a.startswith("--effort=")), "medium")
    known = effort in ("low", "medium", "high")
    return {"effective": settings, "applied": {"effort": effort if known else "medium"}}

# Sei tries it out. Like the real one it does then what the model says.
on_trial = fake_trial.HERE in (led()[0] or "")
trial = None
if not on_trial and aside != ("--no-session-persistence" in sys.argv):
    sys.exit("a private question was not kept private")
session, resumed, model = "", False, "claude-fake"
for arg in sys.argv[1:]:
    if arg.startswith("--session-id=") or arg.startswith("--resume="):
        resumed = arg.startswith("--resume=")
        session = arg.split("=", 1)[1]
    if arg.startswith("--model="):
        model = arg.split("=", 1)[1]

def record(suffix, line):
    if log:
        with open(log + suffix, "a") as f:
            f.write(line.replace("\n", " ") + "\n")

def send(message):
    message.setdefault("session_id", session)
    sys.stdout.write(json.dumps(message) + "\n")
    sys.stdout.flush()

def system(subtype, **more):
    send(dict(type="system", subtype=subtype, **more))

def assistant(ident, *blocks):
    send({"type": "assistant", "parent_tool_use_id": None, "uuid": str(uuid.uuid4()),
          "message": {"id": ident, "role": "assistant", "model": model, "content": list(blocks)}})

def say(ident, text):
    event = lambda **e: send({"type": "stream_event", "parent_tool_use_id": None, "event": e})
    event(type="message_start", message={"id": ident})
    event(type="content_block_start", index=0, content_block={"type": "text", "text": ""})
    event(type="content_block_delta", index=0, delta={"type": "text_delta", "text": text})
    assistant(ident, {"type": "text", "text": text})
    event(type="content_block_stop", index=0)

def payer():
    # What a test says about who pays, in the words of the real one.
    path = (log or "") + ".payer"
    return json.load(open(path)) if os.path.exists(path) else {}

def tool(ident, name, given):
    assistant("msg_" + ident, {"type": "tool_use", "id": ident, "name": name, "input": given})

def answer(ident, text, failed=False):
    send({"type": "user", "parent_tool_use_id": None, "message": {"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": ident, "content": text, "is_error": failed}]}})

def end(prompt=None, **more):
    result = dict({"type": "result", "subtype": "success", "is_error": False,
                   "terminal_reason": "completed", "result": "ok"}, **more)
    if prompt:
        result["user_message_uuid"] = prompt
    send(result)
    system("session_state_changed", state="idle")

def calls(prompt, repeats=False):
    total = int(open(str(log) + ".calls").read())
    may = next(int(a[12:]) for a in sys.argv if a.startswith("--max-turns="))
    begins = lambda n: send({"type": "stream_event", "parent_tool_use_id": None,
                             "event": {"type": "message_start", "message": {"id": "msg_%d" % n}}})
    for n in range(1, total + 1):
        if n > may and not repeats:
            return end(prompt, subtype="error_max_turns", is_error=True, terminal_reason="max_turns",
                       result=None, errors=["Reached maximum number of turns (%d)" % may])
        record(".sent", "asked")
        begins(n)
        # A subagent asks for itself.
        send({"type": "stream_event", "parent_tool_use_id": "sub", "event": {"type": "message_start", "message": {"id": "s"}}})
        for i in range(0 if repeats or n == total else 3):
            tool("c%d.%d" % (n, i), "Bash", {"command": "make"})
            answer("c%d.%d" % (n, i), "ok")
    if repeats and total > may:
        return
    time.sleep(0.3)  # The last answer takes a moment, in which a turn over its limit is stopped.
    end(prompt)

def web(prompt, wanted):
    threading.Thread(target=fake_web.run, args=(wanted, led(), lambda: end(prompt)), daemon=True).start()

def edit(prompt):
    with open("hello.txt", "w") as f:
        f.write("hello\n")
    tool("t1", "Write", {"file_path": os.path.abspath("hello.txt"), "content": "hello\n"})
    answer("t1", "File created")
    say("msg_done", "done")
    end(prompt)

def leave(prompt):
    task = {"task_id": "b1", "task_type": "local_bash", "description": "make watch"}
    tool("t2", "Bash", {"command": "make watch", "run_in_background": True})
    system("background_tasks_changed", tasks=[task])
    system("task_started", tool_use_id="t2", is_backgrounded=True, **task)
    answer("t2", "Command running in background with ID: b1")
    say("msg_left", "left it running")
    end(prompt)
    def later():
        while not os.path.exists((log or "") + ".go"):
            time.sleep(0.02)
        system("task_notification", task_id="b1", tool_use_id="t2", status="completed",
               summary="make watch completed (exit code 0)")
        system("background_tasks_changed", tasks=[])
        system("session_state_changed", state="running")
        time.sleep(0.2)
        say("msg_own", "the watch finished")
        end(origin={"kind": "task-notification"})
        record(".sent", "answered")
    threading.Thread(target=later, daemon=True).start()

def retry(prompt):
    system("api_retry", attempt=1, max_retries=10, error="overloaded_error")
    say("msg_early", "before the summary")
    system("compact_boundary", compact_metadata={"trigger": "auto", "pre_tokens": 1000})
    # The end of something that is not this prompt.
    end(str(uuid.uuid4()), result="not yours")
    time.sleep(0.2)
    say("msg_late", "after the summary")
    end(prompt)

def error(prompt, text):
    how = json.loads(text.rsplit("fake:error", 1)[1])
    if "resetsIn" in how:
        limit = {"status": how.pop("limit", "rejected"), "resetsAt": int(time.time()) + how.pop("resetsIn"), "rateLimitType": "five_hour"}
        send({"type": "rate_limit_event", "rate_limit_info": limit, "uuid": str(uuid.uuid4())})
    send({"type": "assistant", "parent_tool_use_id": None, "uuid": str(uuid.uuid4()), "error": how.pop("error", None),
          "message": {"id": "msg_e", "role": "assistant", "model": "<synthetic>", "usage": {"input_tokens": 0},
                      "content": [{"type": "text", "text": "API Error"}]}})
    end(prompt, **dict({"is_error": True, "terminal_reason": "api_error"}, **how))

def used(prompt):
    asks = [(100, 20, 300), (150, 0, 420)]
    for n, (new, written, read) in enumerate(asks):
        send({"type": "assistant", "parent_tool_use_id": None, "uuid": str(uuid.uuid4()),
              "message": {"id": "msg_%d" % n, "role": "assistant", "model": model, "content": [],
                          "usage": {"input_tokens": new, "cache_creation_input_tokens": written,
                                    "cache_read_input_tokens": read, "output_tokens": 1}}})
        send({"type": "stream_event", "parent_tool_use_id": None,
              "event": {"type": "message_delta", "usage": {"output_tokens": 50}}})
    one = lambda new, written, read, said, cost: {"inputTokens": new, "cacheCreationInputTokens": written,
        "cacheReadInputTokens": read, "outputTokens": said, "costUSD": cost, "contextWindow": 200000}
    end(prompt, model_usage_since_last_result={model: one(250, 20, 720, 100, 0.0021), "small": one(10, 0, 0, 5, 0.0001)})

def diary(prompt, text):
    name, given = text.rsplit("fake:diary ", 1)[1].split(" ", 1)
    given = json.loads(given)
    if "sei" not in servers:
        return end(prompt, subtype="error_during_execution", is_error=True)
    tool("t5", "mcp__sei__" + name, given)
    send({"type": "control_request", "request_id": "may", "request": {"subtype": "can_use_tool",
          "tool_name": "mcp__sei__" + name, "tool_use_id": "t5", "input": given, "permission_suggestions": []}})
    def call():
        send({"type": "control_request", "request_id": "diary", "request": {"subtype": "mcp_message", "server_name": "sei",
              "message": {"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"name": name, "arguments": given}}}})
    def told(response):
        result = response["mcp_response"]["result"]
        with open(str(log) + ".diary", "w") as f:
            json.dump(result, f)
        answer("t5", result["content"], result.get("isError", False))
        if a_bot:
            say("m1", "Noted.")
        end(prompt)
    waiting.update(may=lambda response: call(), diary=told)

def permits(name, given):
    ident, permitted = "t%d" % time.monotonic_ns(), queue.Queue()
    waiting[ident] = lambda response: permitted.put(response["behavior"] == "allow")
    tool(ident, name, given)
    send({"type": "control_request", "request_id": ident, "request": {"subtype": "can_use_tool",
          "tool_name": name, "tool_use_id": ident, "input": given, "permission_suggestions": [],
          "decision_reason_type": "other" if "$" in given.get("command", "") else "workingDir"}})
    return permitted.get()

def tried(prompt, text):
    global trial
    its_own = {"mcp__sei__" + t: None for t in offered}
    if "--tools=" not in sys.argv:
        its_own.update(Bash="shell", Write="file")
    elif given().get("advisorModel") != "":
        # Not one that `--tools=` takes away, and the user's settings may ask for it.
        its_own["advisor"] = None
    trial = fake_trial.Trial(*led(), "messages", its_own, "claude", permits)
    def run():
        try:
            said = trial.turn(text, resumed)
        except OSError as e:
            return end(prompt, is_error=True, terminal_reason="api_error", result=str(e))
        if said is not None:
            say("m1", said)
            end(prompt)
        elif not trial.gone.is_set():
            end(prompt, subtype="error_during_execution", is_error=True)
    threading.Thread(target=run, daemon=True).start()

servers, waiting = [], {}
# What a Bot has of Sei's, which the real one asks for.
offered = ["sei_board"] if a_bot and "--no-session-persistence" not in sys.argv else []
record(".claude", str(os.getpid()))
refuses = log and os.path.exists(log + ".refuse") and open(log + ".refuse").read()
if refuses or resumed and refuses == "":
    record(".sent", "resume-refused")
    send({"type": "result", "subtype": "error_during_execution", "is_error": True,
          "errors": [refuses or "No conversation found with session ID: " + session]})
    sys.exit(1)
record(".sent", "resume" if resumed else "start")
running = None
for line in sys.stdin:
    message = json.loads(line)
    if message["type"] == "control_request":
        request = message["request"]
        if request["subtype"] == "initialize" and request.get("appendSystemPrompt"):
            record(".sent", "instructions:" + request["appendSystemPrompt"])
        if request["subtype"] == "initialize":
            servers = request.get("sdkMcpServers") or []
        if request["subtype"] == "get_settings":
            send({"type": "control_response", "response": {"subtype": "success",
                  "request_id": message["request_id"], "response": goes_by()}})
            continue
        send({"type": "control_response", "response": {
            "subtype": "success", "request_id": message["request_id"],
            "response": {"account": dict({"email": "one@example.test", "apiProvider": "firstParty"}, **payer())}}})
        if request["subtype"] == "interrupt" and running:
            record(".sent", "interrupt")
            if trial:
                trial.stop()
            answer("t3", "interrupted", True)
            end(running, subtype="error_during_execution", is_error=True,
                terminal_reason="aborted_tools", errors=["interrupted"])
            running = None
    elif message["type"] == "control_response":
        response = message["response"]["response"]
        if "behavior" in response:
            record(".sent", "answer:" + response["behavior"])
        waiting.pop(message["response"]["request_id"], lambda response: None)(response)
    elif message["type"] == "user":
        prompt, text = message["uuid"], message["message"]["content"]
        if not isinstance(text, str):
            for one in (one["source"] for one in text if one["type"] == "image"):
                record(".sent", "image:data:%s;%s,%s" % (one["media_type"], one["type"], one["data"]))
            [text] = [one["text"] for one in text if one["type"] == "text"]
        record(".sent", "prompt:" + text)
        mode = text.rsplit("fake:", 1)[-1].split()[0]
        if text.startswith("The user has approved"):
            mode = "ask"
        if text.startswith("You were stopped because you asked"):
            mode = "used"
        if mode == "vanish":
            sys.exit(1)
        system("session_state_changed", state="running")
        for state in ("queued", "started"):
            send({"type": "command_lifecycle", "command_uuid": prompt, "state": state})
        if on_trial:
            running = prompt
            tried(prompt, text)
        elif aside:
            said = "Between us: " + text.splitlines()[-1]
            if text.startswith("<asked>"):
                said = open("review.claude").read()
                with open("asked", "a") as f:
                    f.write(json.dumps(text) + "\n")
            say("m1", said)
            end(prompt)
        elif mode == "hang":
            running = prompt
            tool("t3", "Bash", {"command": "make migrate"})
        elif mode in ("ask", "unsure"):
            running = prompt
            def ran(response):
                if response["behavior"] == "allow":
                    with open("ran.txt", "a") as f:
                        f.write("touch ran.txt\n")
                    answer("t4", "")
                    end(prompt)
            waiting["ask1"] = ran
            tool("t4", "Bash", {"command": "touch ran.txt"})
            send({"type": "control_request", "request_id": "ask1", "request": dict({
                "subtype": "can_use_tool", "tool_name": "Bash", "tool_use_id": "t4",
                "input": {"command": "touch ran.txt", "description": "Worded anew by %d" % os.getpid()},
                "permission_suggestions": [], "decision_reason_type": "other" if mode == "unsure" else "rule"},
                **of_the_user().get("asks", {}))})
        elif mode == "connect":
            running = prompt
            tool("t4", "Bash", {"command": "make"})
            def without(response, prompt=prompt):
                answer("t4", response["behavior"])
                end(prompt)
            waiting["ask1"] = without
            send({"type": "control_request", "request_id": "ask1", "request": {
                "subtype": "can_use_tool", "tool_name": "SandboxNetworkAccess", "tool_use_id": "t9",
                "input": {"host": "vault.example.test"}, "permission_suggestions": []}})
        elif mode == "question":
            running = prompt
            asks = {"questions": [{"question": "Which database?", "header": "Database", "multiSelect": False,
                "options": [{"label": "Postgres", "description": "A server"}, {"label": "SQLite", "description": "A file"}]}]}
            tool("t4", "AskUserQuestion", asks)
            send({"type": "control_request", "request_id": "ask1", "request": {
                "subtype": "can_use_tool", "tool_name": "AskUserQuestion", "tool_use_id": "t4",
                "input": asks, "permission_suggestions": []}})
        elif mode == "diary":
            diary(prompt, text)
        elif mode == "error":
            error(prompt, text)
        elif mode == "web":
            web(prompt, text.rsplit("fake:web", 1)[1])
        elif mode in ("calls", "repeats"):
            running = prompt
            calls(prompt, mode == "repeats")
        else:
            {"used": used, "edit": edit, "leave": leave, "retry": retry}[mode](prompt)
