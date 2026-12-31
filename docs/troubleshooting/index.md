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

### What the Service Wrote Down

The service runs in the background, so what it has to say goes to `daemon.log` in the Space's directory, usually `~/.sei/daemon.log`: for example, that no backup was made, or that the relay is out of reach. Each line starts with the time in UTC. Only you can read the file, and no agent or plugin in a sandbox gets it. Secrets that Sei knows are cut out of it. It can name your Bots, files and addresses, so read it before you give it to anybody. Once it is larger than 4 MiB, Sei goes on in a new file and keeps the last one as `daemon.log.1`.

---

## My Phone or Remote App Cannot Connect

Sei diagnoses connection issues step by step:

1. **Daemon running?** Run `sei daemon status` on your host computer.
2. **Device still paired?** Run `sei device list` and verify your phone or laptop has not been revoked.
3. **Network path reachable?** Sei automatically tries LAN → Tailscale / direct IP → encrypted Relay. If a corporate firewall blocks direct paths, use the official relay with `sei relay login`, or name your own with `sei space set-relay <url>`. `sei host ping <name>` shows how each path went (see [Relay Troubleshooting](../relay.md#troubleshooting)).
4. **Clock skew?** Make sure automatic date & time is enabled on both devices. A relay refuses an invitation from a computer whose clock is wrong.
5. **Upgraded from 0.1?** Then each device has to be [paired once more](#after-an-upgrade-from-01).

---

## A New Version Does Not Start

If Sei [changed to it by itself or with `sei update apply`](../cli/commands.md#how-a-new-version-takes-over), it goes back to the version before by itself. If an error says that nothing opens this Space until it is mended, that was not safe. Nothing is lost:

1. Run `sei update apply`. It gets a signed version that can open the Space. Without a network, add `--from <folder>`.
2. If there is none yet, run `sei daemon upgrade` with a version that worked, or wait: with `sei update set auto`, a daemon that runs with `--hold` looks each hour.

Do not delete `handover.json` in the Space's directory. It says how far the change came.

---

## After an Upgrade from 0.2

- **Upgrade every machine, Worker and client library with it.** An older one is refused, and the message says which side to upgrade. Run `sei daemon upgrade` on the Space's machine.
- **A Session has an ID of its own,** `ses_…`. The part after `ses_` is that of the `agt_…` it had, and commands take both. Scripts that read `session_id` get the new one.
- **Some old Sessions can only be read.** A Session keeps which Bot or agent made it. For work that changed hands before the upgrade, nobody may be able to prove that. `sei logs` still shows such a Session, and `sei agents --json` gives it a `made` without a parent. It takes no message. `sei tasks run` goes on with its Task in a new Session, which is not told what you said in the old one.

## After an Upgrade from 0.1

Version 0.2 connects devices in a new way, which 0.1 does not know. Your Sessions, Tasks and settings stay, and so do Spaces that you exported.

1. **Upgrade both ends together:** the Space's machine, every other machine with `sei`, each Worker, and applications with a client library. A 0.1 and a 0.2 cannot connect to each other. On the Space's machine, then run `sei daemon upgrade`: Sei [asks for that](../cli/commands.md#which-version-opens-a-space) once.
2. **Pair each device once more.** `sei device list` on the Space's machine shows which ones need it. For each of them, run `sei device pair --replace <dev-id>` there. The device keeps its name, its rights, and all that it set up or approved.
3. **Use the link on that device.** On another machine with `sei`, run `sei space add '<link>' --name <name>` with the name it had. On a Worker, run `sei worker join '<link>'`: its workspaces stay. Links that 0.1 made do not work any more.

What else is different:

- **UDP port 7345, no longer TCP.** While a device is paired, Sei answers there on every address of the machine. If a firewall is on, allow it. [`listen`](../cli/commands.md#spaces--pairing) narrows it to one address.
- **Web pages need a [relay](../relay.md).** A browser cannot connect to the Space directly any more.
- **A relay of 0.1 does not work.** Run the new [`sei-relay`](../relay.md#self-hosting-sei-relay-100-open-source), and name it with `https://`. Sei ignores addresses with `ws://` or `wss://`, and says so once in `daemon.log`.
- **`sei device list --json` and `device.list` say `way`:** how a device is connected now, or nothing. It takes the place of `last_transport`, which said how it had been connected last.
- **`host_names` and `web_origins` in `config.toml` do nothing.** You can delete them.

---

## Why Did My Trigger Not Run?

- **For an event:** run `sei channel events <channel-id>`. It lists the last 50 [events](../cli/commands.md#events) and says why nothing came of one. If the event is not in the list, the service did not reach Sei: check the address and the secret there.
- **For a schedule:** run `sei tasks board`. It shows the next time of a Task, and what holds it up.
- **For either:** `sei feed list` shows what waits for your approval, and `sei estop --status` whether you stopped everything.

---

## Why Is My Task Still Running After the Agent Replied?

The agent's turn ended, but it still has background shells, terminals, sub-agents, or delegated work running. Sei keeps the task open until that work settles. Open the task to see what is still running, or stop it there. If Sei cannot confirm the state of some work after a restart, it posts a Feed card so you can decide.

## Why Did Sei Wait Instead of Switching Accounts?

Switching accounts or models mid-session throws away the prompt cache, which can cost more than a short wait. When a quota resets soon, Sei pauses the Session until the reset. Run `sei usage` to see the reset times.

## A Session Does Not Go On After a Restart

If the service ended while a turn ran and nobody can say how that turn ended, Sei does not guess. The Session's waiting messages stay where they are until you had a look: `sei feed list` shows it, and `sei logs <session>` what was stored. All other Sessions go on.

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

- **The disk is full.** Sei keeps some space free and starts nothing new until there is more. Free some space; nothing that is stored is lost. How a turn ends is still stored, and when there is no room even for that, it is stored as soon as there is.
- **The disk is nearly full.** With less than 512 MB free, everything that agents run on this machine stands still, so that a command that writes without an end cannot take the rest. It goes on by itself once 1 GB is free. You can still stop a Session meanwhile. Sei looks at the disk that its own directory is on.
- **Storing takes long, or the log of the database grows.** Mostly another program is busy with the disk, or a program has `sei.db` open and does not let go. Close it.
- **No automatic backup could be made.** The card says why. Work goes on, but there is no fresh copy.
- **Sei stopped storing.** It could not tell whether its last write was kept, so it writes nothing more. Restart the daemon: it reads what is there and goes on from that.

---

## Tracing Costs, Stalls & Offline Replay

- **Inspect execution traces & spend**: `sei trace <task>` shows where the time and tokens of its newest run went. `sei usage --by goal` or `--by purpose` sums up all of it, reviews and other calls beside the turns included.
- **Export to your own stack**: Enable opt-in local or private OpenTelemetry (`OTLP`) and Prometheus `/metrics` export in [`config.toml`](../cli/commands.md#where-time-and-tokens-went) — works even with `sei daemon start --offline` when targeting loopback or a declared private collector.
- **Reproduce a failure without spending credits**: Run `sei debug replay <session-id>` to step through recorded events offline.
