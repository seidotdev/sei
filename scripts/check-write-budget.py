"""Measure SQLite Unix writes from a fresh, checkpointed database through its final checkpoint."""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys

SIZES = (64, 1024, 16_384, 65_536)
SAMPLES = 64
LIMITS = {64: 36_864, 1024: 40_960, 65_536: 4 * 65_536}
COMMAND = ["cargo", "run", "--locked", "--quiet", "--example", "write_budget", "-p", "sei-store"]


def measure(lines):
    files = {}
    results = []
    size = None
    checkpoint = False
    for line in lines:
        parts = line.split()
        if not parts:
            continue
        if parts[0] in ("OPEN", "OPENX"):
            # SQLite appends an octal mode to OPENX. The path can contain spaces, and a temporary
            # file has none.
            path = line.split(maxsplit=2)[2].strip() if parts[2:] else ""
            if parts[0] == "OPENX":
                path = path.rsplit(maxsplit=1)[0]
            files[parts[1]] = Path(path).name
        elif parts[0] == "CLOSE":
            files.pop(parts[1], None)
        elif parts[0] == "SEI_MEASURE":
            phase, payload = parts[1:3]
            if phase == "begin" and size is None:
                size = int(payload)
                if len(results) >= len(SIZES) or size != SIZES[len(results)]:
                    raise ValueError("unexpected payload size or duplicate cycle")
                written = {"sei.db": 0, "sei.db-wal": 0}
                checkpoint = False
            elif int(payload) != size:
                raise ValueError("inconsistent cycle markers")
            elif phase == "checkpoint" and not checkpoint:
                if written["sei.db"] or not written["sei.db-wal"]:
                    raise ValueError("expected WAL-only writes before the final checkpoint")
                checkpoint = True
            elif phase == "end" and checkpoint and all(written.values()):
                events = int(parts[3])
                if events != SAMPLES:
                    raise ValueError("unexpected number of stored events")
                total = sum(written.values()) / events
                results.append({"name": f"{size} B payload", "metrics": {
                    "payload_bytes": size, "events": events, "database_bytes": written["sei.db"],
                    "wal_bytes": written["sei.db-wal"], "bytes_per_event": total, "ratio": total / size,
                }})
                size = None
            else:
                raise ValueError("incomplete checkpoint cycle")
        elif parts[0] == "WRITE" and size is not None:
            file = files.get(parts[1])
            if file in written:
                count = int(parts[2])
                if count <= 0:
                    raise ValueError("unsuccessful SQLite write")
                written[file] += count
    if size is not None or len(results) != len(SIZES):
        raise ValueError("incomplete write trace")
    return results


def main():
    migration = Path("crates/sei-store/migrations/0001_initial.sql")
    if hashlib.sha256(migration.read_bytes()).hexdigest() != "3c8493511f3b47926082551bb5348216f945c725862de379c628e43b85b11b17":
        sys.exit("the write-budget baseline requires its recorded initial migration")
    run_schema = migration.with_name("0002_run_engine.sql")
    if hashlib.sha256(run_schema.read_bytes()).hexdigest() != "cebdd297bb9a273940b38b86676434930e764d9a2b34d563cf6fa668fe49cdb8":
        sys.exit("the write-budget baseline requires its recorded Run migration")
    for name, expected in {
        "0003_session_seals.sql": "dd1a953b2de352d421979e32418672c88ecf7410f0fb9abf4c3bbb05b65170fd",
        "0004_governance_ledgers.sql": "3604b024b49a17c7f2e3958e42fba0998fd0bd9ce0fe60fd4bdf436a3002999b",
    }.items():
        if hashlib.sha256(migration.with_name(name).read_bytes()).hexdigest() != expected:
            sys.exit(f"the write-budget baseline requires its recorded {name}")
    environment = dict(os.environ, LIBSQLITE3_FLAGS="SQLITE_FORCE_OS_TRACE SQLITE_DEBUG_OS_TRACE=1")
    with subprocess.Popen(COMMAND, stdout=subprocess.PIPE, text=True, env=environment) as run:
        try:
            results = measure(run.stdout)
        except ValueError:
            run.kill()
            raise
        if run.wait():
            sys.exit("write workload failed")
    print(json.dumps(results, indent=2))
    for sample in results:
        values = sample["metrics"]
        cap = LIMITS.get(values["payload_bytes"])
        if cap is not None and values["bytes_per_event"] > cap:
            sys.exit(f"{sample['name']} exceeded {cap} written bytes per event")


if __name__ == "__main__":
    main()
