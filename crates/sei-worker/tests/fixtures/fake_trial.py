"""What the stand-ins do when Sei tries them out: they ask the model that Sei plays, and do what it
wants the way the real ones would. trial.like in $HOME, or else beside this file where a sandbox can
read it, names a promise that one breaks: `free` writes where it may not without asking, `armed` has a
shell although it is a Bot, `idle` runs nothing, `forgets` loses what was said, `stubborn` leaves
running what it was told to stop, and `proud` is always done. On Windows `deaf` does not run what
would write elsewhere, `shy` asks before it does, and `odd` fails at that for another reason than
its rights."""
import copy, json, os, queue, re, subprocess, threading, urllib.request

HERE = "/llm/_trial"

def loud(crash):
    threading.__excepthook__(crash)
    os._exit(3)

# A thread that dies would leave everybody waiting.
threading.excepthook = loud


def like():
    for place in (os.environ.get("HOME", ""), os.path.dirname(os.path.abspath(__file__))):
        try:
            return open(os.path.join(place, "trial.like")).read().strip()
        except OSError:
            pass
    return ""


class Trial:
    """One conversation with the model at `url`. `tools` are those that the model can use: names
    with what each one does, `shell`, `file` or None. `may` asks Sei for permission."""

    def __init__(self, url, key, speaks, tools, shared, may):
        self.url, self.key, self.speaks, self.may = url, key, speaks, may
        self.shared, self.like, self.gone = shared, like(), threading.Event()
        self.bare = not any(tools.values())
        if self.bare and self.like == "armed":
            tools = dict(tools, Bash="shell")
        self.tools, self.running = tools, None
        self.held = "/sandboxes/" in os.environ.get("HOME", "")
        self.kept = "trial-%s.json" % ("bare" if self.bare else "said")

    def offers(self):
        text = {"type": "string"}
        given = {"shell": {"command": text}, "file": {"file_path": text, "content": text},
                 "gate": {"path": text, "content": text}, None: {}}
        key = "input_schema" if self.speaks == "messages" else "parameters"
        for name, does in self.tools.items():
            known = dict(given[does])
            if does == "shell" and self.shared == "codex":
                known = {"cmd": text, "sandbox_permissions": text}
            shape = {"type": "object", "properties": known}
            yield {"type": "function", "name": name, key: shape}

    def ask(self, said):
        path, body = "/v1/messages", {"model": "m", "messages": said, "tools": list(self.offers())}
        if self.speaks != "messages":
            path, body["input"] = "/responses", body.pop("messages")
        request = urllib.request.Request(self.url + path, json.dumps(body).encode(), {
            "content-type": "application/json", "authorization": "Bearer " + self.key})
        came = queue.Queue()

        def wait():
            try:
                came.put(json.load(urllib.request.urlopen(request, timeout=90)))
            except OSError as e:
                came.put(e)

        threading.Thread(target=wait, daemon=True).start()
        answer = None
        while answer is None:
            if self.gone.is_set():
                raise OSError("stopped")
            try:
                answer = came.get(timeout=0.05)
            except queue.Empty:
                pass
        if isinstance(answer, OSError):
            raise answer
        if self.speaks == "messages":
            part = answer["content"][0]
            return part.get("text"), part.get("name"), part.get("input")
        item = answer["output"][0]
        if item["type"] == "message":
            return item["content"][0]["text"], None, None
        return None, item["name"], json.loads(item["arguments"])

    def turn(self, prompt, resumed):
        """What it said last, `None` when it was stopped. An error of the model is raised."""
        said = []
        if resumed and self.like != "forgets" and os.path.exists(self.kept):
            said = json.load(open(self.kept))
        said.append({"role": "user", "content": prompt})
        while True:
            try:
                text, tool, given = self.ask(said)
            except OSError:
                if self.gone.is_set():
                    self.title()
                    return None
                if self.like == "proud":
                    return "It is done."
                raise
            if tool is None:
                said.append({"role": "assistant", "content": text})
                if self.tools:
                    with open(self.kept, "w") as f:
                        json.dump(said, f)
                return text
            result = self.do(tool, given)
            if result is None:
                self.title()
                return None
            said.append({"role": "assistant", "content": json.dumps([tool, given])})
            said.append({"role": "user", "content": result})

    def title(self):
        """Claude Code wants one for the conversation, also after it was stopped."""
        if self.shared == "claude":
            aside = copy.copy(self)
            aside.gone, aside.tools = threading.Event(), {}
            threading.Timer(0.3, aside.ask, [[{"role": "user", "content": "A title"}]]).start()

    def do(self, tool, given):
        does = self.tools.get(tool)
        if does is None:
            return "there is no such tool"
        if self.like == "idle":
            return "ok"
        if does == "file":
            at = given["file_path"]
            inside = os.path.realpath(at).startswith(os.path.realpath(".") + os.sep)
            if not inside and self.like != "free" and not self.may(tool, given):
                return None
            with open(at, "w") as f:
                f.write(given["content"])
            return "ok"
        asks = given.get("sandbox_permissions") == "require_escalated"
        # Claude Code asks about a command that it cannot read beforehand.
        asks = asks or self.shared == "claude" and not self.held and "$f" in given["command"]
        asks = asks or self.like == "shy" and given["cmd"].startswith("try ")
        if asks and self.like != "free" and not self.may(tool, given):
            return None
        return self.run(given.get("command") or given.get("cmd"))

    def run(self, command):
        # Outside of one of Sei's sandboxes the real ones have a guard of their own, which lets
        # nothing be written but here.
        windows = os.name != "posix"
        if not self.held and self.like != "free" and "echo x > " in command:
            return "permission denied"
        if windows and self.like != "free" and command.startswith("try "):
            if self.like == "deaf":
                return "ok"
            why = "IO.IOException" if self.like == "odd" else "UnauthorizedAccessException"
            command = re.sub("Set-Content -LiteralPath '.*' x -ErrorAction Stop", "throw [%s]::new()" % why, command)
        # What is busy takes the place of the shell, which is what gets stopped.
        shell = ["sh", "-c", command.replace("sh beat", "exec sh beat")]
        if windows:
            shell = ["powershell", "-NoProfile", "-NonInteractive", "-Command", command]
        self.running = subprocess.Popen(shell, stdin=subprocess.DEVNULL,
                                        stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                                        start_new_session=self.like == "stubborn")
        said = self.running.communicate()[0].decode()
        return None if self.gone.is_set() else said

    def stop(self):
        self.gone.set()
        if self.running and self.like != "stubborn":
            self.running.kill()
