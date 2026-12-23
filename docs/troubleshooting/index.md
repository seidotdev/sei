# Troubleshooting

## Run the Built-In Diagnostic First

```bash
sei doctor
```

It checks your settings, the service, the database, the free disk space and the installed coding agents. It starts nothing and changes nothing, so you can also run it when the service does not start. A line with `!` needs your attention and says why.

To add the result to a bug report, run:

```bash
sei doctor --bundle
```

This writes one JSON file. It has versions, numbers and states, such as how many runs failed. It has no prompts, code, names, paths or keys, and Sei sends it nowhere. Read it, then attach it.

---

## My Phone or Remote App Cannot Connect

Sei diagnoses connection issues step by step:

1. **Daemon running?** Run `sei status` on your host computer to confirm `sei daemon` is active.
2. **Device still paired?** Run `sei device list` and verify your phone or laptop has not been revoked.
3. **Network path reachable?** Sei automatically tries LAN → Tailscale / direct IP → encrypted Relay. If direct paths are blocked by a corporate firewall, pair with `--relay`; `sei host ping <name>` shows how each path went (see [Relay Troubleshooting](../relay.md#troubleshooting)).
4. **Clock skew?** Make sure automatic date & time is enabled on both devices, as encrypted handshakes reject large clock drift.

---

## Why Did My Trigger Not Run?

Open **Tasks › Triggered › Event Log** (or run `sei triggers logs`) to inspect every incoming event. When an event arrives but does not start a run, Sei classifies it under one of four clear reasons:

| Reason | What it means & how to fix |
|---|---|
| **Disabled** | Repository triggers start disabled by default for safety. Enable the trigger in **Tasks › Triggered** or with `sei triggers enable <name>`. |
| **Filter Mismatch** | The event arrived, but its branch, label, author, or event type did not match the trigger's `on:` filter. |
| **Missing Permission / Tool Grant** | The trigger requested a tool or external grant that has not been approved yet. Approve it in **Feed** or **Settings › Security**. |
| **No Eligible Worker** | No online Worker matched the required repository, OS, or capability tags. Check `sei status` to bring a matching Worker online. |

When sharing a link to a specific execution with a teammate, Sei uses opaque execution links (`/open/executions/<id>`) that open directly in their app if they have access to that Space.

---

## Why Is My Task Still Running After the Agent Replied?

The agent's turn ended, but it still has background shells, terminals, sub-agents, or delegated work running. Sei keeps the task open until that work settles. Open the task to see what is still running, or stop it there. If Sei cannot confirm the state of some work after a restart, it posts a Feed card so you can decide.

## Why Did Sei Wait Instead of Switching Accounts?

Switching accounts or models mid-session throws away the prompt cache, which can cost more than a short wait. When a quota resets soon, Sei pauses the Session until the reset. Run `sei usage` to see the reset times.

## One Agent Is Quarantined After a Restart

If one agent's saved state is damaged or incompatible, Sei sets that agent aside and starts everything else normally. A damaged agent never blocks the daemon. Upgrades on large installations run in the background with visible progress while you keep working.

---

## Why Was an MCP Tool Quarantined?

Sei pins every approved MCP tool by the cryptographic hash of its name, description, parameter schema, and annotations. If an upstream MCP server changes a tool's definition or adds a new tool mid-session, Sei holds that tool back at once, because the new text could be written to mislead your agents. The server's other tools go on:

```bash
sei mcp pins <server>                 # Read what it was and what it is now
sei mcp trust <server> --seen <code>  # Approve what you just read
```

---

## A Card Says That Something Is Wrong With the Storage

`sei daemon status` shows the same as the card in `sei feed`, and `sei daemon db verify` checks what is stored. The card goes away by itself when the cause is gone.

- **The disk is full.** Sei keeps some space free and starts nothing new until there is more. Free some space; nothing that is stored is lost.
- **The disk is nearly full.** With less than 512 MB free, everything that agents run on this machine stands still, so that a command that writes without an end cannot take the rest. It goes on by itself once 1 GB is free. You can still stop a Session meanwhile. Sei looks at the disk that its own directory is on.
- **Storing takes long, or the log of the database grows.** Mostly another program is busy with the disk, or a program has `sei.db` open and does not let go. Close it.
- **No automatic backup could be made.** The card says why. Work goes on, but there is no fresh copy.
- **Sei stopped storing.** It could not tell whether its last write was kept, so it writes nothing more. Restart the daemon: it reads what is there and goes on from that.

---

## Tracing Costs, Stalls & Offline Replay

- **Inspect execution traces & spend**: `sei trace <task>` shows where the time and tokens of its newest run went. `sei usage --by goal` or `--by purpose` sums up all of it, reviews and other calls beside the turns included.
- **Export to your own stack**: Enable opt-in local or private OpenTelemetry (`OTLP`) and Prometheus `/metrics` export in **Settings › Observability** — works even with `sei daemon start --offline` when targeting loopback or a declared private collector.
- **Reproduce a failure without spending credits**: Run `sei debug replay <session-id>` to step through recorded events offline.
