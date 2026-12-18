# Quickstart

Get from zero to a live coding session — controllable from both your desktop and your phone — in three minutes.

## 1. Start Sei on Your Computer

```bash
sei daemon
```

In single-machine mode, `sei daemon` starts both your control server and a local Worker automatically. Your machine is immediately ready to run coding agents.

To keep Sei running automatically after reboot:

```bash
sei daemon install-service
```

## 2. Connect a Coding Agent

Open the Sei app (or run `sei agents setup`) to detect the coding CLIs already installed on your machine — such as Claude Code, Codex, or OpenCode — or install one with a single click.

Sei uses your existing CLI accounts and leaves your personal CLI configuration files untouched.

## 3. Delegate Your First Task

Add any Git repository or folder in Sei (or press `⌘L` / `Ctrl+L` to message **`@sei`** from anywhere, or `⌘K` / `Ctrl+K` to search and jump):

1. Click your project in **Projects** to open its built-in **Project Coordinator**.
2. Choose your preferred coding agent (for example, Claude Code or Codex).
3. Type what you want built or fixed and press Enter.

Your Project Coordinator dispatches an isolated delegated **Session** with a Git checkpoint before changes begin, so you can open the live workspace anytime to inspect diffs, steer, fork, or rewind safely.

## 4. Connect Your Phone or Second Laptop

Pair additional devices directly using cryptographic public keys — no cloud account required:

1. On your computer, run `sei pair` (or click **Pair Device** in Settings).
2. Scan the QR code or paste the one-time pairing link in the Sei app on iOS, Android, or another desktop.
3. Your devices connect end-to-end encrypted — whether you are on the same Wi-Fi, on Tailscale, or on cellular data through the open-source relay.

You can now review diffs, answer agent questions in **Feed**, approve commands, and kick off new tasks from anywhere.

## Next Steps

- [Configure Supported Coding Agents](./agents.md)
- [Learn Feed & Tasks](../guide/feed-and-tasks.md)
- [Add a Second Machine](../multi-machine/overview.md)
