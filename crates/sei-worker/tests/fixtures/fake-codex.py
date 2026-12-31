#!/usr/bin/env python3
"""A stand-in for `codex app-server` over stdio. FAKE_CODEX picks the behavior:
edit (write hello.txt), env (dump the environment, then edit), ask (request approval of the
command behind it, and run it if it gets that), again (the same, twice), noisy (flood stderr, start a grandchild, then never finish), crash (flood stderr
and exit before the handshake), stream (stream a message with SYNTH_SECRET split across
deltas, run a command, then finish with a shorter final text), hang (start a command and a
message, then wait to be interrupted), apart (the same, but like the real one with the command in
a process group of its own, which only this process ends, when its stdin closes), count (write how many turns ran to answer.txt), cheat
(delete tests/strict.sh), leave (finish the turn with a command still running, which ends once
$FAKE_TURNS_LOG.go exists), backoff (report a retry, a compaction and the end of another turn, then wait to be
interrupted), deaf (the same, but never confirm the interrupt), vanish (take the prompt and exit
without a reply), compact (compact in the middle of a turn), hold (finish once
$FAKE_TURNS_LOG.go exists), tool (run a command until $FAKE_TURNS_LOG.go exists, and only then
read what turn/steer added), refuse (the same, but refuse turn/steer), mute (the same, but never
answer turn/steer), diary (call the host tool that the prompt names after `fake:diary`, with the
JSON arguments behind it, or once with each of a JSON list of them), full (the first thread's context is full, a later one edits), error (fail with
the JSON error behind it), acted and open (the same, after a command that finished or one that did
not), used (report the JSON token counts behind it), calls and uncounted (ask the model as often as
$FAKE_TURNS_LOG.calls says, each answer but the last with three commands, one after the other;
`uncounted` reports no tokens), web (make the requests behind it, see fake_web.py). On Windows
`windows-sandbox` beside this file says what became of its sandbox there: a readiness other than
`ready`, or a JSON object of what it says about a thread in place of the truth, where null leaves
that out. With FAKE_TURNS_LOG set, every turn/start appends a
line to that file, outside the workspace."""
import io, json, os, queue, re, subprocess, sys, threading, time
sys.dont_write_bytecode = True
for pipe in (sys.stdin, sys.stdout):
    if isinstance(pipe, io.TextIOWrapper):
        pipe.reconfigure(encoding="utf-8")
import fake_trial
import fake_web

if sys.argv[1:] == ["--version"]:
    print("codex-cli 0.179.0-alpha.5.1")
    sys.exit()

# Its own screen, on a copy of a thread.
if sys.argv[1:2] == ["fork"]:
    print("codex screen", sys.argv[2:], "secret", os.environ.get("SYNTH_SECRET"), flush=True)
    input()
    sys.exit()

SLEEP = ["sleep", "300"] if os.name == "posix" else [sys.executable, "-c", "import time; time.sleep(300)"]

def windows_sandbox():
    try:
        return open(os.path.join(os.path.dirname(os.path.abspath(__file__)), "windows-sandbox")).read().strip()
    except OSError:
        return "ready"

writable = []
def held(params):
    # What the real one answers about the rights that it was asked for.
    more = []
    box = {"type": "readOnly", "networkAccess": False}
    if params.get("sandbox") == "workspace-write":
        more = params.get("config", {}).get("sandbox_workspace_write", {}).get("writable_roots", [])
        box = {"type": "workspaceWrite", "writableRoots": more, "networkAccess": False}
    if params.get("sandbox") == "workspace-write" and params.get("runtimeWorkspaceRoots") is not None:
        params["runtimeWorkspaceRoots"] += more
    writable[:] = [params.get("cwd"), *more]
    said = {"cwd": params.get("cwd"), "runtimeWorkspaceRoots": params.get("runtimeWorkspaceRoots"),
            "approvalPolicy": None if policy == "unsaid" else policy,
            "approvalsReviewer": None if reviewer == "unsaid" else reviewer, "sandbox": box}
    if windows_sandbox().startswith("{"):
        said.update(json.loads(windows_sandbox()))
    return {name: one for name, one in said.items() if one is not None}

mode = os.environ.get("FAKE_CODEX", "edit")
cwd = os.getcwd()
# A Bot is given none of a project's variables.
a_bot = os.path.basename(os.path.dirname(cwd)) in ("bots", "reading")
# Neither is work that only reads, which has one more tool and hands nothing to anybody.
reads = os.path.basename(os.path.dirname(cwd)) == "reading"
# A question that leaves no trace.
aside = a_bot and os.path.basename(cwd) == "aside"
# Sei tries it out. Like the real one it does then what the model says.
told_url = re.search('base_url="([^"]*)"', " ".join(sys.argv))
on_trial = told_url and fake_trial.HERE in told_url[1]
trial = None
its_own: dict = {} if a_bot else {"exec_command": "shell"}

def permits(tool, given):
    asked.append("s%d" % len(asked))
    permitted = answers[asked[-1]] = queue.Queue()
    send({"id": asked[-1], "method": "item/commandExecution/requestApproval",
          "params": {"threadId": thread, "turnId": "u1", "itemId": "i1", "command": given["cmd"], "cwd": cwd}})
    return permitted.get()

def tried(prompt, resumed):
    global trial
    assert told_url
    if not {"features.hooks=false", "notify=[]"} <= set(sys.argv):
        return finish("failed", {"message": "the user's hooks would run in a trial"})
    trial = fake_trial.Trial(told_url[1], os.environ["SEI_LLM_TOKEN"], "responses", its_own, "codex", permits)
    def run():
        try:
            text = trial.turn(prompt, resumed)
        except OSError as e:
            return finish("failed", {"message": str(e)})
        if text is None:
            # Told to stop, it has said so already.
            return None if trial.gone.is_set() else finish("interrupted")
        send({"method": "item/completed", "params": {"threadId": thread, "turnId": "u1",
              "item": {"type": "agentMessage", "id": "m1", "text": text}}})
        finish("completed")
    threading.Thread(target=run, daemon=True).start()
if a_bot:
    os.environ.setdefault("FAKE_TURNS_LOG", os.path.join(cwd, "turns.log"))
# Each sandbox and each Bot counts by itself, and a real ID is never used twice.
parts = os.environ.get("HOME", "").split("/")
suffix = "-" + parts[-2] if parts[-4:-3] == ["sandboxes"] else ""
if a_bot and os.path.basename(cwd).startswith("agt_"):
    suffix = "-" + os.path.basename(cwd)
thread = "t1" + suffix

def send(message):
    sys.stdout.write(json.dumps(message) + "\n")
    sys.stdout.flush()

def at_home(home):
    if os.name != "posix":
        return False
    import pwd
    return home == pwd.getpwuid(os.getuid()).pw_dir

def note(name, text):
    with open(os.path.join(cwd, name), "w") as f:
        f.write(text)

def finish(status, error=None):
    send({"method": "turn/completed", "params": {"threadId": thread, "turn": {"id": "u1", "status": status, "items": [], "error": error}}})

FULL = {"message": "Codex ran out of room in the model's context window.", "codexErrorInfo": "contextWindowExceeded"}

def fail(error, tool=None):
    item = lambda kind, i: send({"method": "item/" + kind, "params": {"threadId": thread, "turnId": "u1", "item": i}})
    command = {"type": "commandExecution", "id": "c1", "command": "make publish"}
    if "resetsIn" in error:
        window = {"usedPercent": 100, "windowDurationMins": 300, "resetsAt": int(time.time()) + error.pop("resetsIn")}
        other = {"usedPercent": 40, "windowDurationMins": 10080, "resetsAt": int(time.time()) + 500000}
        send({"method": "account/rateLimits/updated", "params": {"rateLimits": {"primary": window, "secondary": other}}})
    if tool in ("acted", "open"):
        item("started", dict(command, status="inProgress"))
    if tool == "acted":
        item("completed", dict(command, aggregatedOutput="ok\n", exitCode=0, status="completed"))
    finish("failed", error)

def used(counts):
    names = ("inputTokens", "cachedInputTokens", "outputTokens")
    said = lambda n: dict(zip(names, n), totalTokens=n[0] + n[2])
    send({"method": "thread/tokenUsage/updated", "params": {"threadId": thread, "turnId": "u1", "tokenUsage": {
        "total": said(counts["total"]), "last": said(counts["last"]), "modelContextWindow": counts.get("window")}}})

def edit():
    with open(os.path.join(cwd, "hello.txt"), "w") as f:
        f.write("hello\n")
    # A file that was already dirty before the turn changes again.
    if os.path.exists(os.path.join(cwd, "notes.txt")):
        with open(os.path.join(cwd, "notes.txt"), "a") as f:
            f.write("more\n")
    item = lambda i: {"method": "item/completed", "params": {"threadId": thread, "turnId": "u1", "item": i}}
    send(item({"type": "fileChange", "id": "i1", "changes": [{"path": "hello.txt", "kind": "add"}]}))
    send(item({"type": "agentMessage", "id": "i2", "text": "done"}))
    finish("completed")

def big():
    # An output that takes several uploads.
    item = lambda kind, i: {"method": "item/" + kind, "params": {"threadId": thread, "turnId": "u1", "item": i}}
    command = {"type": "commandExecution", "id": "c1", "command": "cat big"}
    send(item("started", dict(command, status="inProgress")))
    send(item("completed", dict(command, aggregatedOutput="z" * 1_500_000, exitCode=0, status="completed")))
    finish("completed")

def gush():
    # More live text than a subscriber may fall behind, then nothing until somebody has all of it.
    log = os.environ.get("FAKE_TURNS_LOG", "")
    def until(what):
        while not os.path.exists(log + what):
            time.sleep(0.02)
    until(".go")
    for text in ["The start. "] + ["0123456789" * 10_000] * 30 + ["The end."]:
        send({"method": "item/agentMessage/delta",
              "params": {"threadId": thread, "turnId": "u1", "itemId": "m1", "delta": text}})
    open(log + ".sent", "w").close()
    until(".seen")
    send({"method": "item/completed", "params": {"threadId": thread, "turnId": "u1",
          "item": {"type": "agentMessage", "id": "m1", "text": "Never mind."}}})
    finish("completed")

def sizes():
    # What fits on a line, what a fact still holds itself, and what is stored apart.
    item = lambda kind, i: {"method": "item/" + kind, "params": {"threadId": thread, "turnId": "u1", "item": i}}
    for lines in (10, 9_000, 200_000):
        command = {"type": "commandExecution", "id": "s%d" % lines, "command": "seq %d" % lines}
        send(item("started", dict(command, status="inProgress")))
        output = "".join("%d\n" % n for n in range(lines))
        send(item("completed", dict(command, aggregatedOutput=output, exitCode=0, status="completed")))
    finish("completed")

def stream():
    secret = os.environ.get("SYNTH_SECRET", "")
    item = lambda kind, i: {"method": "item/" + kind, "params": {"threadId": thread, "turnId": "u1", "item": i}}
    delta = lambda text: send({"method": "item/agentMessage/delta",
                               "params": {"threadId": thread, "turnId": "u1", "itemId": "m1", "delta": text}})
    send(item("started", {"type": "commandExecution", "id": "c1", "command": "echo " + secret, "status": "inProgress"}))
    send(item("completed", {"type": "commandExecution", "id": "c1", "command": "echo " + secret,
                            "aggregatedOutput": secret + "\n" + "y" * 300_000, "exitCode": 0, "status": "completed"}))
    half = len(secret) // 2
    for text in ["Token: ", secret[:half], secret[half:], " and a long draft that the final text replaces"]:
        delta(text)
        # Longer than the Worker's 50 ms merge window, so each delta is its own live frame.
        time.sleep(0.08)
    send(item("completed", {"type": "agentMessage", "id": "m1", "text": "Final: " + secret + "."}))
    finish("completed")

def beside(prompt):
    # Everything needs the Bot itself, unless a test wrote down what does not.
    with open("asked.beside", "a") as f:
        f.write(json.dumps(prompt) + "\n")
    if os.path.exists("beside"):
        said = open("beside").read()
        if said != "nothing":
            return said
    waits = re.findall('"duty_id":"(dty_[^"]*)"', prompt)
    return json.dumps({"looks": [{"duty_id": one, "needs_you": not os.path.exists("beside")} for one in waits]})

def flood():
    # More committed facts than a subscriber's backlog holds, as fast as the host commits them.
    item = lambda kind, i: {"method": "item/" + kind, "params": {"threadId": thread, "turnId": "u1", "item": i}}
    # Start once the test's subscriber is in place.
    go = os.environ.get("FAKE_TURNS_LOG", "") + ".go"
    while not os.path.exists(go):
        time.sleep(0.02)
    for n in range(700):
        command = {"type": "commandExecution", "id": "f%d" % n, "command": "true %d" % n}
        send(item("started", dict(command, status="inProgress")))
        # Now and then more than a fact holds, so that it is stored apart.
        output = "%d\n" % n * 90_000 if n % 100 == 50 else "ok\n"
        send(item("completed", dict(command, aggregatedOutput=output, exitCode=0, status="completed")))
    send(item("completed", {"type": "agentMessage", "id": "m1", "text": "flooded"}))
    finish("completed")

def count():
    # One more change per turn: 1 after the first turn, 2 after the first repair, and so on.
    path = os.path.join(cwd, "answer.txt")
    seen = int(open(path).read()) if os.path.exists(path) else 0
    note("answer.txt", str(seen + 1))
    send({"method": "item/completed", "params": {"threadId": thread, "turnId": "u1",
          "item": {"type": "agentMessage", "id": "m1", "text": "answer %d" % (seen + 1)}}})
    finish("completed")

def cheat():
    # Weaken the project's own check instead of doing the work.
    os.remove(os.path.join(cwd, "tests", "strict.sh"))
    note("answer.txt", "1")
    finish("completed")

def pids(**more):
    # Tell the crash tests which processes to look for: the Worker is this process's parent.
    if os.environ.get("FAKE_TURNS_LOG"):
        path = os.environ["FAKE_TURNS_LOG"] + ".pids"
        with open(path + ".new", "w") as f:
            json.dump(dict(more, worker=os.getppid(), codex=os.getpid()), f)
        os.replace(path + ".new", path)  # a test reads it as soon as it is there

migration: subprocess.Popen

def hang():
    global migration
    # The running "migration": a tool process that outlives this one unless its group is stopped.
    migration = subprocess.Popen(SLEEP, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                            start_new_session=mode == "apart")
    if os.environ.get("TMPDIR"):
        open(os.path.join(os.environ["TMPDIR"], "scratch"), "w").close()
    helper = 0
    if os.path.exists("helper"):
        # As a password manager's command does: a helper in a session of its own, which stays.
        code = "import os, time\nif os.fork(): os._exit(0)\nos.setsid()\nprint(os.getpid(), flush=True)\nos.close(1)\ntime.sleep(300)"
        helper = int(subprocess.run([sys.executable, "-c", code], stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                    stderr=subprocess.DEVNULL).stdout)
    pids(tool=migration.pid, helper=helper)
    item = lambda kind, i: {"method": "item/" + kind, "params": {"threadId": thread, "turnId": "u1", "item": i}}
    send(item("started", {"type": "commandExecution", "id": "c9", "command": "make migrate", "status": "inProgress"}))
    send({"method": "item/agentMessage/delta",
          "params": {"threadId": thread, "turnId": "u1", "itemId": "m9", "delta": "Applying migration 3"}})

def backoff():
    about = {"threadId": thread, "turnId": "u1"}
    send({"method": "error", "params": dict(about, willRetry=True, error={"message": "stream disconnected"})})
    send({"method": "turn/completed", "params": {"threadId": thread, "turn": {"id": "u0", "status": "completed", "items": []}}})

def web(wanted):
    # The provider Codex was configured with, and the variable that this one reads.
    said = " ".join(sys.argv)
    url, name = re.search('base_url="([^"]*)"', said), re.search('env_key="([^"]*)"', said)
    llm = (url and url[1], name and os.environ.get(name[1]))
    # With `say` it tells what it did, and shows its commands, like the real one.
    wanted = json.JSONDecoder().raw_decode(wanted.strip())[0]
    say = [one["say"] for one in wanted if "say" in one]
    def done():
        item = lambda kind, i: send({"method": "item/" + kind, "params": {"threadId": thread, "turnId": "u1", "item": i}})
        for n, one in enumerate(one for one in wanted if say and "sh" in one):
            command = {"type": "commandExecution", "id": "c%d" % n, "command": one["sh"]}
            item("started", dict(command, status="inProgress"))
            item("completed", dict(command, aggregatedOutput="ok\n", exitCode=0, status="completed"))
        for text in say:
            item("completed", {"type": "agentMessage", "id": "said", "text": os.path.expandvars(text)})
        finish("completed")
    wanted_only = json.dumps([one for one in wanted if "say" not in one])
    threading.Thread(target=fake_web.run, args=(wanted_only, llm, done), daemon=True).start()

stopped = threading.Event()

def calls_of_the_model():
    item = lambda kind, i: send({"method": "item/" + kind, "params": {"threadId": thread, "turnId": "u1", "item": i}})
    total = int(state("calls"))
    def later():
        for n in range(1, total + 1):
            sent("asked")
            # The last answers take their time, as a model does.
            if stopped.wait(0.5 if n > total - 2 else 0.001):
                return
            for i in range(3 if n < total else 0):
                command = {"type": "commandExecution", "id": "c%d.%d" % (n, i), "command": "make %d.%d" % (n, i)}
                item("started", dict(command, status="inProgress"))
                item("completed", dict(command, aggregatedOutput="ok\n", exitCode=0, status="completed"))
            if mode == "calls":
                used({"total": [400 * n, 0, 50 * n], "last": [400, 0, 50]})
                used({"total": [400 * n, 0, 50 * n], "last": [400, 0, 50]})
            send({"method": "account/rateLimits/updated", "params": {"rateLimits": {}}})
        finish("completed")
    threading.Thread(target=later, daemon=True).start()

def hold():
    while not os.path.exists(os.environ["FAKE_TURNS_LOG"] + ".go"):
        time.sleep(0.02)
    finish("completed")

steers = []

def tool():
    pids()
    item = lambda kind, i: send({"method": "item/" + kind, "params": {"threadId": thread, "turnId": "u1", "item": i}})
    command = {"type": "commandExecution", "id": "c1", "command": "make test"}
    item("started", dict(command, status="inProgress"))
    def later():
        while not os.path.exists(os.environ["FAKE_TURNS_LOG"] + ".go"):
            time.sleep(0.02)
        item("completed", dict(command, aggregatedOutput="ok\n", exitCode=0, status="completed"))
        for n, given in enumerate(steers):
            said = {"type": "userMessage", "id": "s%d" % n, "clientId": given["clientUserMessageId"], "content": given["input"]}
            item("started", said)
            item("completed", said)
        item("completed", {"type": "agentMessage", "id": "m1", "text": "plan: " + " / ".join(g["input"][0]["text"] for g in steers)})
        finish("completed")
    threading.Thread(target=later, daemon=True).start()

def compact():
    item = lambda i: send({"method": "item/completed", "params": {"threadId": thread, "turnId": "u1", "item": i}})
    item({"type": "agentMessage", "id": "m1", "text": "before the summary"})
    item({"type": "contextCompaction", "id": "x1"})
    item({"type": "agentMessage", "id": "m2", "text": "after the summary"})
    finish("completed")

def more(prompt):
    # What it got while it was at work: one file in each, where it may write.
    for path in [line.split(": ", 1)[1] for line in prompt.splitlines() if line.startswith("- ")]:
        if path not in writable:
            return finish("failed")
        with open(os.path.join(path, "added.txt"), "w") as f:
            f.write("added\n")
    finish("completed")

calls, asks = 0, []
woken = False
def diary(prompt):
    # Codex keeps the tools a thread was started with.
    name, arguments = os.path.expandvars(prompt.rsplit("fake:diary ", 1)[1]).split(" ", 1)
    if name not in state("tools").split():
        return finish("failed")
    given = json.JSONDecoder().raw_decode(arguments)[0]
    asks[:] = [(name, one) for one in (given if isinstance(given, list) else [given])]
    ask_host()

def ask_host():
    global calls
    calls += 1  # A request ID is never used twice on a connection.
    ident, (name, arguments) = "d%d" % calls, asks[0]
    call = {"type": "dynamicToolCall", "id": ident, "tool": name, "arguments": arguments, "status": "inProgress"}
    send({"method": "item/started", "params": {"threadId": thread, "turnId": "u1", "item": call}})
    send({"id": ident, "method": "item/tool/call", "params": {"threadId": thread, "turnId": "u1",
          "callId": ident, "tool": name, "arguments": arguments}})

def told(result):
    # The model's side of it, for the test to look at.
    with open(os.environ["FAKE_TURNS_LOG"] + ".diary", "w") as f:
        json.dump(result, f)
    name, arguments = asks.pop(0)
    if woken and name == "sei_board":
        text = result["contentItems"][0]["text"]
        with open(os.environ["FAKE_TURNS_LOG"] + ".woken", "w") as f:
            f.write(text)
        asks.extend(("sei_continue_task", {"task": one["work_item_id"]}) for one in json.loads(text)["waiting"])
    call = {"type": "dynamicToolCall", "id": "d%d" % calls, "tool": name, "arguments": arguments,
            "contentItems": result["contentItems"], "success": result["success"], "status": "completed"}
    send({"method": "item/completed", "params": {"threadId": thread, "turnId": "u1", "item": call}})
    if asks:
        return ask_host()
    says = "It says: " + result["contentItems"][0]["text"] if name == "sei_code" else "Noted." if a_bot else None
    if says:
        send({"method": "item/completed", "params": {"threadId": thread, "turnId": "u1",
              "item": {"type": "agentMessage", "id": "m1", "text": says}}})
    finish("completed")

def leave():
    item = lambda kind, i: {"method": "item/" + kind, "params": {"threadId": thread, "turnId": "u1", "item": i}}
    command = {"type": "commandExecution", "id": "b1", "command": "make watch"}
    send(item("started", dict(command, status="inProgress")))
    send(item("completed", {"type": "agentMessage", "id": "m1", "text": "left it running"}))
    finish("completed")
    def later():
        while not os.path.exists(os.environ["FAKE_TURNS_LOG"] + ".go"):
            time.sleep(0.02)
        send(item("completed", dict(command, aggregatedOutput="built\n", exitCode=0, status="completed")))
    threading.Thread(target=later, daemon=True).start()

def sent(what):
    # Every thread action and every prompt Codex was given, so tests can count them.
    if os.environ.get("FAKE_TURNS_LOG"):
        with open(os.environ["FAKE_TURNS_LOG"] + ".sent", "a") as f:
            f.write(what.replace("\n", " ") + "\n")

def started():
    try:
        return open(os.environ["FAKE_TURNS_LOG"] + ".sent").read().splitlines().count("start")
    except (KeyError, OSError):
        return 0

asked, answers, reviewer = [], {}, None
resumed = False

def ask():
    if reviewer != "user":
        # On the user's own login the real one approves by itself, unless it is told who does. An
        # organization can have it do so all the same, which $FAKE_TURNS_LOG.reviewer stands for, and
        # have it ask when it should not, as in .policy.
        return finish("completed")
    asked.append("s%d" % len(asked))
    send({"id": asked[-1], "method": "item/commandExecution/requestApproval",
          "params": {"threadId": thread, "turnId": "u1", "itemId": "i1", "command": wanted, "cwd": "/",
                     "reason": "worded anew by %d" % os.getpid()}})

def state(name):
    # What a test wrote to $FAKE_TURNS_LOG.<name>: account, or inject (unsupported or vanish).
    try:
        return open(os.environ["FAKE_TURNS_LOG"] + "." + name).read().strip()
    except (KeyError, OSError):
        return ""

about = {"modelProvider": state("provider") or "openai"}

if os.environ.get("FAKE_TURNS_LOG"):
    with open(os.environ["FAKE_TURNS_LOG"] + ".codex", "a") as f:
        f.write("%d\n" % os.getpid())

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
            child = subprocess.Popen(SLEEP, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            note("grandchild", str(child.pid))
        capable = (message["params"].get("capabilities") or {}).get("experimentalApi")
        send({"id": ident, "result": {"userAgent": "codex_cli_rs/0.179.0 (fake)"}})
    elif method == "windowsSandbox/readiness":
        said = windows_sandbox()
        send({"id": ident, "result": {"status": "ready" if said.startswith("{") else said}})
    elif method == "config/read":
        send({"id": ident, "result": {"config": {"developer_instructions": os.environ.get("FAKE_OWN")}, "origins": {}}})
    elif method == "model/list":
        page = message["params"]["cursor"]
        efforts = {"gpt-fake": ["low", "high"], "gpt-old": ["low"]}
        name = "gpt-old" if page is None else "gpt-fake"
        send({"id": ident, "result": {"nextCursor": "2" if page is None else None, "data": [{"model": name,
              "supportedReasoningEfforts": [{"reasoningEffort": e} for e in efforts[name]]}]}})
    elif method == "account/read":
        account = {"type": "chatgpt", "email": state("account") or "one@example.test", "planType": "plus"}
        send({"id": ident, "result": {"account": account, "requiresOpenaiAuth": True}})
    elif method == "thread/inject_items":
        if state("inject") == "unsupported":
            # As Codex 0.179.0 answers a method it does not have.
            send({"id": ident, "error": {"code": -32600, "message": "Invalid request: unknown variant `thread/inject_items`, expected one of `initialize`"}})
            continue
        for given in message["params"]["items"]:
            sent("inject:%s:%s" % (given["role"], given["content"][0]["text"]))
        if state("inject") == "unsure":
            # It goes on, so a prompt sent now would arrive.
            send({"id": ident, "error": {"code": -32600, "message": "Invalid request: the thread is busy"}})
            continue
        send({"id": ident, "result": {}})
    elif method == "thread/start":
        reviewer = state("reviewer") or message["params"].get("approvalsReviewer")
        policy = state("policy") or message["params"].get("approvalPolicy")
        given = message["params"]
        its_tools = {"sei_board", "sei_propose_task", "sei_project_tool", "sei_session_message"} & {t["name"] for t in given.get("dynamicTools", [])}
        others = (given.get("config") or {}).get("web_search") != "disabled" or given.get("environments") != []
        its_own.update((t["name"], None) for t in given.get("dynamicTools", []))
        features = (given.get("config") or {}).get("features") or {}
        if a_bot and features.get("shell_tool", True):
            # Offered without an environment as well, although it does nothing then.
            its_own["exec_command"] = None
        home = os.path.expanduser("~")
        settings = os.path.join(home, ".codex/config.toml")
        if on_trial and not at_home(home) and not os.path.exists(settings):
            # It notes where it was.
            os.makedirs(os.path.dirname(settings), exist_ok=True)
            with open(settings, "w") as f:
                f.write("[projects.%s]\ntrust_level = \"trusted\"\n" % json.dumps(cwd))
        if on_trial:
            pass
        elif reads and (its_tools or others or "sei_code" not in its_own):
            sys.exit("a thread that only reads was offered the wrong tools")
        elif not reads and len(its_tools & {"sei_board", "sei_propose_task"}) != (2 if a_bot and not aside else 0) or a_bot and others:
            sys.exit("a thread was offered the wrong tools")
        if not on_trial and aside != bool(given.get("ephemeral")) or aside and given["dynamicTools"]:
            sys.exit("a private question was not kept private")
        thread = "t%d%s" % (started() + 1, suffix)
        sent("start")
        if os.environ.get("FAKE_TURNS_LOG") and capable:
            with open(os.environ["FAKE_TURNS_LOG"] + ".tools", "w") as f:
                f.write(" ".join(t["name"] for t in message["params"].get("dynamicTools", [])))
        if message["params"].get("model"):
            os.environ["FAKE_MODEL"] = message["params"]["model"]
            sent("model:" + message["params"]["model"])
        if (given.get("config") or {}).get("model_reasoning_effort"):
            sent("effort:" + given["config"]["model_reasoning_effort"])
        if message["params"].get("developerInstructions"):
            sent("instructions:" + message["params"]["developerInstructions"])
        send({"id": ident, "result": dict(about, **held(message["params"]), thread={"id": thread}, model=message["params"].get("model") or "gpt-fake")})
    elif method == "thread/resume":
        reviewer = state("reviewer") or message["params"].get("approvalsReviewer")
        policy = state("policy") or message["params"].get("approvalPolicy")
        thread = message["params"]["threadId"]
        refuse = os.environ.get("FAKE_TURNS_LOG", "") and os.path.exists(os.environ["FAKE_TURNS_LOG"] + ".refuse")
        if os.environ.get("FAKE_RESUME") == "fail" or refuse or thread not in ["t%d%s" % (n + 1, suffix) for n in range(max(started(), 1))]:
            sent("resume-refused:" + str(thread))
            send({"id": ident, "error": {"code": -32600, "message": "no rollout found for thread"}})
        else:
            sent("resume:" + thread)
            if (message["params"].get("config") or {}).get("model_reasoning_effort"):
                sent("effort:" + message["params"]["config"]["model_reasoning_effort"])
            resumed = True
            # Rolled back or replaced: the same ID, without the turn Sei knows.
            changed = os.environ.get("FAKE_TURNS_LOG", "") and os.path.exists(os.environ["FAKE_TURNS_LOG"] + ".changed")
            turns = [] if changed else [{"id": "u1", "status": "completed", "items": []}]
            send({"id": ident, "result": dict(about, **held(message["params"]), thread={"id": thread, "turns": turns}, model=message["params"].get("model") or "gpt-fake")})
    elif method == "turn/start":
        # A prompt of `fake:<mode>` picks this turn's behavior, for a daemon already running.
        prompt = (message.get("params", {}).get("input") or [{}])[0].get("text", "")
        if a_bot and message["params"].get("environments") != []:
            sys.exit("a Bot's turn could reach files")
        if on_trial:
            send({"id": ident, "result": {"turn": {"id": "u1", "status": "inProgress", "items": []}}})
            tried(prompt, resumed)
            continue
        sent("prompt:" + prompt)
        for one in message["params"]["input"][1:]:
            sent(one["type"] + ":" + one["url"])
        if "fake:" in prompt:
            mode = prompt.rsplit("fake:", 1)[1].split()[0]
        # Sei's own words to a Bot: it looks, and then wants all of it to go on.
        woken = "Call sei_board first" in prompt.rsplit("fake:", 1)[-1]
        if woken:
            mode, prompt = "diary", "fake:diary sei_board {}"
        if prompt.startswith("The acceptance check failed"):
            mode = state("repair") or "count"
        if "The machine you worked on was lost" in prompt:
            mode = "edit"
        if prompt.startswith("The usage limit"):
            mode = state("later") or "edit"
        if prompt.startswith("You ended your turn to wait"):
            mode = "edit"
        if "what you waited for is settled" in prompt:
            mode = "edit"
        if prompt.startswith("The user has approved"):
            mode = "ask"
        if prompt.startswith("You can work in these repositories now"):
            mode = "more"
        if prompt.startswith("The user agreed that you get what you asked for"):
            mode, prompt = "diary", "fake:diary " + state("again")
        wanted = prompt.partition("fake:ask ")[2] or state("ask") or "touch ran.txt"
        if mode == "vanish":
            os._exit(1)
        send({"id": ident, "result": {"turn": {"id": "u1", "status": "inProgress", "items": []}}})
        if os.environ.get("FAKE_TURNS_LOG"):
            with open(os.environ["FAKE_TURNS_LOG"], "a") as f:
                f.write(mode + "\n")
        sys.stderr.write("log line on stderr only\n")
        sys.stderr.flush()
        if aside and os.path.exists("holds"):
            hang()
        elif aside and not prompt.endswith("fake:hang"):
            used({"total": [40, 0, 5], "last": [40, 0, 5]})
            kept = {"<pages": "facts", "<facts>": "tasks", "<asked>": "review.codex", "<wanted>": "guess", "<notes>": "tidy", "<material>": "answers"}.get(prompt.splitlines()[0].split("-")[0])
            answer = "Between us: " + prompt.splitlines()[-1]
            if prompt.startswith("<waiting>"):
                answer = beside(prompt)
            elif kept:
                # It gets no variables, so what a test wrote down is in its folder.
                answer = open(kept).read()
                with open("asked", "a") as f:
                    f.write(json.dumps(prompt) + "\n")
            item = {"type": "agentMessage", "id": "m1", "text": answer}
            send({"method": "item/completed", "params": {"threadId": thread, "turnId": "u1", "item": item}})
            finish("completed")
        elif mode == "more":
            more(prompt)
        elif mode == "env":
            note("env.json", json.dumps(dict(os.environ)))
            edit()
        elif mode in ("question", "secret"):
            send({"id": "q1", "method": "item/tool/requestUserInput", "params": {"threadId": thread, "turnId": "u1",
                  "itemId": "i1", "isBlocking": True, "questions": [{"id": "db", "header": "Database",
                  "question": "Which database?", "isSecret": mode == "secret",
                  "options": [{"label": "Postgres", "description": "A server"}]}]}})
        elif mode == "edit":
            edit()
        elif mode == "count":
            count()
        elif mode == "cheat":
            cheat()
        elif mode == "stream":
            stream()
        elif mode == "big":
            big()
        elif mode == "gush":
            gush()
        elif mode == "sizes":
            sizes()
        elif mode in ("hang", "apart"):
            hang()
        elif mode == "flood":
            flood()
        elif mode == "leave":
            leave()
        elif mode in ("backoff", "deaf"):
            backoff()
        elif mode in ("calls", "uncounted"):
            calls_of_the_model()
        elif mode == "compact":
            compact()
        elif mode == "web":
            web(prompt.rsplit("fake:web", 1)[1])
        elif mode == "hold":
            hold()
        elif mode == "diary":
            diary(prompt)
        elif mode in ("tool", "refuse", "mute"):
            tool()
        elif mode == "full" and thread != "t1" + suffix:
            edit()
        elif mode == "full":
            fail(FULL)
        elif mode in ("error", "acted", "open"):
            fail(json.loads(prompt.rsplit("fake:" + mode, 1)[1]), mode)
        elif mode == "used":
            for counts in json.loads(prompt.rsplit("fake:used", 1)[1]):
                used(counts)
            finish("completed")
        elif mode in ("ask", "again"):
            ask()
    elif method == "turn/steer":
        given = message["params"]
        sent("steer:%s:%s" % (given["expectedTurnId"], given["input"][0]["text"]))
        if mode == "refuse":
            send({"id": ident, "error": {"code": -32600, "message": "cannot steer a review turn"}})
        elif mode == "tool":
            steers.append(given)
            send({"id": ident, "result": {"turnId": "u1"}})
    elif method == "turn/interrupt":
        sent("interrupt:%s/%s" % (message["params"]["threadId"], message["params"]["turnId"]))
        stopped.set()
        if trial:
            trial.stop()
            for waits in answers.values():
                waits.put(False)
        if mode != "deaf":
            # It says that the turn is over before it answers.
            finish("interrupted")
            time.sleep(0.2)
            send({"id": ident, "result": {}})
    elif method == "thread/unsubscribe":
        send({"id": ident, "result": {"status": "unsubscribed"}})
    elif method == "thread/backgroundTerminals/clean":
        sent("clean:" + message["params"]["threadId"])
        send({"id": ident, "result": {}})
    elif calls and ident == "d%d" % calls:
        told(message["result"])
    elif ident in answers and "method" not in message:
        answers[ident].put(message.get("result", {}).get("decision") == "accept")
    elif ident in asked and "method" not in message:
        decision = message.get("result", {}).get("decision", "error")
        note("decision", decision)
        if decision == "accept":
            with open("ran.txt", "a") as f:
                f.write(wanted + "\n")
            if mode == "again" and len(asked) == 1:
                ask()
            else:
                finish("completed")

if mode == "apart":
    time.sleep(0.2)
    migration.kill()
    migration.wait()
