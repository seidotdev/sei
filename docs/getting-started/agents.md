# Supported Coding Agents

Sei orchestrates the coding CLIs you already use instead of replacing them. You can run multiple agents side by side, switch models or providers mid-project, and keep one unified conversation history.

## Built-In Support

Sei connects natively to:

- **Claude Code**
- **Codex**
- **Pi**
- **OpenCode**, in a [sandbox workspace](../cli/commands.md#sandboxes)
- **Other coding agents**, through a [plugin](../cli/commands.md#plugins) that says how to run them, in a sandbox workspace

Codex and Claude Code run commands in their own sandboxes. On Linux, Claude Code needs `bubblewrap` and `socat` for that, and does not start without them. These four agents can run in a [sandbox workspace](../cli/commands.md#sandboxes), which holds the whole program. Pi has no sandbox of its own, so elsewhere Sei gives it less: it works only while you wait at a terminal, and it can read and edit files in the workspace but cannot run commands. It does not follow symbolic links, never touches Git's own files, and does not change files that configure agents, editors or hooks, such as `sei.json`, `.claude` or `.vscode`. This limits what Pi offers its model. It is not a sandbox around the Pi program itself, so use it with a Pi you trust.

## Detecting or Installing Agents

When you first open Sei, the onboarding flow scans your machine for installed coding CLIs and lets you install missing ones into their standard locations.

You can manage agents anytime in **Settings › Agents** or from the terminal:

```bash
sei provider list --check-updates
sei provider install codex
sei provider update codex
```

From **Settings › Agents**, you can:

- Choose your default agent per project or globally.
- Pin or test multiple versions of a CLI side by side.
- Check live authentication and usage quota status across accounts.
- Pin an account to a project or Bot, so work and personal accounts run side by side.
- See which models and reasoning levels each installed CLI version supports for each account. Sei checks this when a Worker starts or an account changes, so it never sends work to a model your CLI cannot run.

Sei reads quota status only from real responses and from sources you authorize. It never reads other apps' saved sign-in tokens to poll private usage endpoints.

## Repository Instructions & Git Identity

- **Local overrides**: Besides the shared instruction files in a repository, Sei reads a gitignored `AGENTS.local.md` in the project's root for your personal additions, up to 64 KiB. They are added after your own Codex, Claude Code or Pi instructions and never replace them, and they also reach managed worktrees, where nothing is written. A file that links outside the project is refused.
- **Git identity per connection**: Give each Space or connection its own Git commit author. Sei sets it per run and never edits your `~/.gitconfig`.

## Using One Set of Credentials Across Multiple Machines

On a single computer, agents automatically use the credentials already configured on that machine.

When you connect remote Workers to your `sei daemon`, you do **not** need to copy API keys or OAuth tokens onto every worker machine. Your `sei daemon` holds your configured credentials centrally and authenticates agent requests on behalf of authorized Workers. See [Security & Approvals](../guide/security.md) for details.
