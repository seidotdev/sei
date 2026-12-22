"""Requests that the stand-ins make like the real ones: to the address, and with the permission,
that they were given. `wanted` is a list of {git}, the arguments of a Git command, or {at, with, method, path, body, model, wait}: `at` and
`with` name a service or `llm`, and `wait` holds a request back until $FAKE_TURNS_LOG.<wait> is
there. $FAKE_TURNS_LOG.part has what arrived so far; $FAKE_TURNS_LOG.web has, at the end, the
answers and everything this process was given."""
import http.client, json, os, subprocess, time, urllib.parse

def given(name, llm):
    if name == "llm":
        return llm
    prefix = "SEI_SVC_" + name.upper()
    return os.environ.get(prefix + "_URL"), os.environ.get(prefix + "_LEASE")

def ask(one, llm, log):
    if "git" in one:
        done = subprocess.run(["git"] + one["git"], stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        return {"status": done.returncode, "body": done.stdout.decode()}
    while "wait" in one and not os.path.exists(log + "." + one["wait"]):
        time.sleep(0.02)
    url = given(one["at"], llm)[0] + one.get("path", "")
    permission = given(one.get("with", one["at"]), llm)[1]
    parts = urllib.parse.urlsplit(url)
    body = one.get("body") or (json.dumps({"model": one["model"]}) if "model" in one else None)
    connection = http.client.HTTPConnection(parts.hostname, parts.port, timeout=60)
    path = parts.path + ("?" + parts.query if parts.query else "")
    connection.request(one.get("method", "POST" if body else "GET"), path, body,
                       {"Authorization": "Bearer " + permission, "Content-Type": "application/json"})
    answer, got = connection.getresponse(), b""
    whole = True
    try:
        while piece := answer.read1(65536):
            got += piece
            with open(log + ".part", "ab") as f:
                f.write(piece)
    except (http.client.HTTPException, OSError):
        whole = False
    return {"status": answer.status, "body": got.decode(), "whole": whole,
            "url": url, "permission": permission}

def run(wanted, llm, done):
    log = os.environ["FAKE_TURNS_LOG"]
    answers = [ask(one, llm, log) for one in json.loads(wanted)]
    with open(log + ".web.new", "w") as f:
        json.dump({"answers": answers, "environment": dict(os.environ), "worker": os.getppid()}, f)
    os.rename(log + ".web.new", log + ".web")
    done()
