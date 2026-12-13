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

## 3. Start Your First Session

Open any Git repository in Sei (or press `⌘K` / `Ctrl+K` to open the **Intent Bar**):

1. Pick your project folder.
2. Choose your preferred agent (for example, Claude Code or Codex).
3. Type what you want built or fixed and press Enter.

Sei creates an isolated Git checkpoint before changes begin so you can inspect diffs, fork a branch, or rewind safely at any time.

## 4. Connect Your Phone, Laptop, or Teammates

### Option A: Sign in with a Free Sei Account (Default, Recommended)

1. Sign in with Apple, GitHub, Google, Passkey, or Email in the Sei app (or run `sei login` in your terminal). Sei Account is **free forever** with no device or seat limits.
2. Sign in with the same account on your iPhone, Android phone, laptop, or browser.
3. Confirm the 6-digit verification code on your existing trusted device — all of your Spaces appear and connect automatically with end-to-end encryption.

### Option B: Skip Sign-In (Pure Public-Key Pairing)

Prefer not to use a cloud account? Click **Continue without an account** anytime:

1. On your computer, run `sei pair` (or click **Pair Device** in Settings).
2. Scan the QR code or paste the pairing link in the Sei app on iOS, Android, or another desktop.
3. Your devices connect directly using cryptographic public keys — whether you are on the same Wi-Fi, on Tailscale, or on cellular data.

You can now review diffs, answer agent questions in **Feed**, approve commands, and kick off new tasks from anywhere.

## Next Steps

- [Configure Supported Coding Agents](./agents.md)
- [Learn Feed & Tasks](../guide/feed-and-tasks.md)
- [Add a Second Machine or Team Workspace](../multi-machine/overview.md)
