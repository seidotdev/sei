#!/usr/bin/env python3
"""Stands in for the `tailscale` command. It keeps what it is told beside itself."""
import json, os, pathlib, subprocess, sys, time

here = pathlib.Path(sys.argv[0]).parent
args = sys.argv[1:]
if args == ["status", "--json"]:
    print(json.dumps({"BackendState": "Running", "Self": {"DNSName": "m.example.ts.net."}}))
elif args == ["funnel", "status", "--json"]:
    taken = here / "taken"
    print(taken.read_text() if taken.exists() else "{}")
else:
    child = subprocess.Popen(["/bin/sleep", "600"])
    (here / "told").write_text(" ".join(args))
    (here / "up").write_text(f"{os.getpid()} {child.pid} ")
    print("Available on the internet:\n\nhttps://m.example.ts.net:8443/", flush=True)
    time.sleep(600)
