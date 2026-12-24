# Quickstart

Get from zero to a first coding session in a few minutes, in a terminal. Apps for desktops and phones are planned.

## 1. Start Sei on Your Computer

```bash
sei daemon start
```

This starts Sei on this machine, ready to run coding agents. It keeps running until `sei daemon stop` or a restart of the machine. Starting it with the machine is planned. Until then, add the command to what your system runs when you log in.

On [Windows](./install.md#windows), do all of this inside WSL 2, and start Sei with `sei daemon start --hold`.

## 2. Connect a Coding Agent

```bash
sei provider list
```

This shows which coding CLIs Sei finds on your machine, such as Claude Code, Codex or OpenCode, and whether you are signed in. `sei provider install codex` installs one.

Sei uses your existing CLI accounts and leaves your personal CLI configuration files untouched.

## 3. Run Your First Task

```bash
sei project add ~/code/my-app
sei exec --project <project-id> "Find out why the login test is slow"
```

The first command prints the project's ID. The second starts a **Session** in the project's folder and shows its answer. Before a turn, Sei takes a snapshot of your files, so you can [go back](../cli/commands.md#checkpoints).

- `sei agents` lists your Sessions, and `sei -r <session-id> "…"` goes on with one.
- `sei bot set sei --harness codex`, and then `sei bot send sei "…"`, talks to the built-in Bot, which can suggest and start Tasks.
- `sei feed list` shows what waits for your answer.

## 4. Connect Your Second Machine

On the first machine, let Sei listen on your own network. Put this line at the top of `~/.sei/config.toml`:

```toml
listen = "0.0.0.0:7345"     # private addresses only; public ones are refused
```

Then restart Sei and invite the second machine:

```bash
sei daemon stop && sei daemon start
sei device pair
```

This prints a link that works once, for 5 minutes. On the second machine, with Sei installed:

```bash
sei space add <link> --name desk
sei --host desk agents
```

- **No account is needed.** The two machines know each other by their keys, and everything between them is encrypted end to end.
- **If the two share no network,** use Tailscale, or a [relay](../relay.md) that you run yourself. The relay cannot read what passes through.
- **Phones come later:** the phone apps are planned.

## Next Steps

- [Configure Supported Coding Agents](./agents.md)
- [Learn Feed & Tasks](../guide/feed-and-tasks.md)
- [Add a Second Machine](../multi-machine/overview.md)
