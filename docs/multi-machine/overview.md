# Multi-Machine Setup

Sei uses the **exact same binary and workflow** whether you run on a single laptop or a multi-machine personal fleet.

## Two Deployment Modes

| Mode | Command | When to use |
|---|---|---|
| **Single machine** | nothing to set up | Your agents run where you work |
| **Several machines** | `sei worker` on each other one | Linux machines (a server, a cloud VM, a GPU box) run Sessions for your Space |

There is no separate server product to learn. The Space stays on one machine, with its history, settings and credentials. The others only run what it gives them.

---

## Scaling from One Machine to Multiple Hosts

Sei scales cleanly without adding external database infrastructure:

- **Fast Single-Backend SQLite**: Every `sei daemon` uses local SQLite with a separate, rebuildable full-text search index and local content-addressed object storage (for attachments, non-Git checkpoints, and sealed delegated Sessions).
- **Horizontal Multi-Space Scaling**: Split independent projects or environments into separate Spaces (one `sei daemon` per Space) and pick one with `--host`. Seeing them together in an app is planned.
- **More machines for one Space**: Each `sei worker` works for one Space. A machine can work for two Spaces if it runs two of them, each with its own `--state-dir`.
- **Spaces stay apart**: Nothing passes from one Space to another by itself. Moving a branch with its summary is planned.

---

## Adding Remote Workers

A Worker is a Linux machine with the same version of Sei (or [one that was tried together with it](#keeping-the-version-of-sei-the-same)), `bubblewrap`, `git` and the coding CLIs you want to use there. The Space can be on macOS or Linux. Give the Space a [credential for a model](../cli/commands.md#credentials-that-sei-keeps) first, because the CLIs on a Worker never use a login of their own.

If you can reach the machine over SSH, one command does all of it from the Space's machine:

```bash
sei worker bootstrap ssh://me@build-1
```

It copies Sei to `~/.sei-worker` there, pairs it and starts it. SSH is used for that only, and your keys and agent are not lent to the machine. If the machine is of another kind than this one, name the right file with `--binary`. Sei checks the signature of a release, which has to be beside the file, or you give the file's `--sha256`.

Without SSH, invite the machine and accept there:

```bash
sei worker invite --name build-1      # on the Space's machine
sei worker join <link>                # on the other one
sei worker run
```

`sei worker run` works until it is stopped, and connects again by itself after an interruption. To have it start with the machine, let systemd run it:

```ini
# ~/.config/systemd/user/sei-worker.service
[Service]
ExecStart=%h/.sei-worker/sei worker run --state-dir %h/.sei-worker/state
Restart=on-failure

[Install]
WantedBy=default.target
```

If the machine has other work to do, say how much of it Sei may use: `sei worker run --max-cpus 8 --max-ram 32 --gpus 0`. That holds for everything it runs for the Space, taken together.

### Running work there

Only [sandboxes](../cli/commands.md#sandboxes) go to other machines. Name one when you make the workspace:

```bash
sei workspace new <project-id> --checkout sandbox --worker build-1
sei exec --workspace <workspace-id> "Run the whole test suite and fix what fails"
```

The Space's own copy of the files stays the one that counts. It is sent before a turn, and what the turn changed comes back when it ends, before any check judges it. Files that Git ignores are not sent: let a `setup` hook in `sei.json` make them.

To move a Session that exists already, with everything in its files:

```bash
sei session move <session-id> --worker build-1
sei session move <session-id> --worker local
```

Your own project folder never moves. Such a Session goes on in a copy of it, as a sandbox, and the folder stays as it is.

To keep the Space's machine free of Sessions, start it with `sei daemon start --no-worker`. Its Bots still answer there. Sandboxes that are on no machine yet go to the connected Worker that has the CLI and the least to do.

### When a machine goes away

- **For up to 5 minutes** its work goes on there by itself, and is picked up where it was when the connection is back. Nothing is sent twice.
- **After that** a Task's run goes on on another machine, as its next attempt, from the last files that came back. What the lost machine still did is not used. If it returns, those files are kept in the workspace's repository, under `refs/sei/aside/`.
- **An emergency stop** does not count a machine as stopped because it is silent. `sei estop --status` shows its turns as not confirmed until it is back and has stopped them.
- **`sei worker drain <name>`** gives a machine no more turns. What runs there ends first, and the next attempt is somewhere else.

A machine with less than 5 GiB free gets no new turns until it has more room. If it drops below 512 MB, what runs there stands still until 1 GB is free.

A machine that has no copy it needs any more removes it by itself. It never touches anything outside its own directory.

### Keeping the version of Sei the same

A Worker gets work only if its version of Sei is that of the Space, or if both were tried together. What was tried, and with which coding CLIs, is signed with each release. `sei worker list` shows each machine's version, and why it gets no work.

You can let a machine follow [the version of its Space](../cli/commands.md#newer-versions). Say so on that machine, because pairing alone does not allow it:

```bash
sei worker allow-updates --state-dir ~/.sei-worker/state                  # and start `sei worker run` again
sei worker allow-updates --state-dir ~/.sei-worker/state --least 0.4.0    # none below this
sei worker allow-updates --state-dir ~/.sei-worker/state --off            # no more
```

- **The Space only names a version.** The machine gets that itself, from where Sei is released, and takes it only if the makers of Sei signed it and it is newer. No program or command comes from the Space. `--preview` allows previews too. What you allowed holds for this one Space.
- **Something has to start it again.** That is a systemd service with `Restart=`, enabled as above. A machine where you only typed `sei worker run` does not change by itself.
- **One machine after the other.** A machine that works gets no new turns, ends what runs, and then changes. That is so only if another one can do its work meanwhile. If none can, it waits until it is free. `sei worker update <name>` does not wait for another one, and also works if the Space is not set to `auto`.
- **Whoever has to go first does.** If a machine would stop working for the Space after a change, it changes before the Space does. If that cannot be, the Space does not change by itself, and a card names those machines. `sei update apply` changes the Space all the same.
- **If a new version does not start there** three times, the one before goes on, and a card says so. No other machine gets it by itself then. `sei worker update <name>` tries it on one that you choose. If it works there, the others get it too.
- **If a machine is not heard of after a change,** Sei does not take that for a failure, because it may be the network. The machine keeps the new version, and a card tells you after half an hour. No other machine changes meanwhile.

---

## Switching Spaces

In Sei, each `sei daemon` is a **Space**. You can connect to multiple Spaces at once — for example, your home workstation (`Home`) and a lab server (`Lab`):

- **Direct public-key pairing**: Pair any Space with a QR code or one-time pairing link (`sei space add <pair-link>`) — zero cloud account required.
- **Switch Spaces**: `sei space switch <name>` uses that Space for every command, and `sei --host <name> <command>` for one.
- **Planned, with the apps**: One place for the approvals of all Spaces, and moving a branch with its summary from one Space into another.

---

## Relay & Self-Hosting

When your phone, laptop, or remote Workers sit behind separate networks without a direct LAN or Tailscale path, **`sei-relay`** provides end-to-end encrypted traversal with zero port forwarding. Use the free official relay, where the owner of the Space signs in once, or run the open-source `sei-relay` yourself, without any account.

See the dedicated **[Relay Guide](../relay.md)** for full setup, security guarantees, and self-hosting configuration.
